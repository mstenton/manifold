//! A blocking client for the daemon's socket. The CLI and any frontend use
//! this; nothing here is special to one of them.

use crate::model::{Context, Item};
use crate::protocol::{
    Check, Hello, PROTOCOL, PrefixInfo, RelationInfo, Request, Response, ScopeInfo, ScopeRef,
    StatusInfo, WireRank,
};
use crate::rank::Order;
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// How long a client waits in silence for the daemon before giving up with a
/// clear message. The daemon sends a heartbeat every
/// [`server::HEARTBEAT`](crate::server::HEARTBEAT) while a query runs, so
/// this limits silence, never the total length of a query.
pub const SILENCE: Duration = Duration::from_secs(10);

pub struct Client {
    reader: BufReader<UnixStream>,
    /// Bytes of a message that has begun to arrive (kept across a timeout so
    /// the next read carries on from the same place).
    pending: Vec<u8>,
    /// Watch messages that arrived while a request waited for its own reply;
    /// `recv` hands them out first, so a call never swallows one.
    backlog: std::collections::VecDeque<Response>,
    writer: UnixStream,
    next_id: u64,
    next_gen: u64,
    explain: bool,
    literal: bool,
    relation: Option<String>,
    order: Order,
}

/// The finished answer to one query.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct QueryResult {
    /// The final ranked list, best first.
    pub items: Vec<Item>,
    /// Where each item stands, in step with `items`.
    pub ranks: Vec<WireRank>,
    pub partial: bool,
    /// For a scoped query: the id of the scope's parent, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// For a scoped query (sent so, or made so by a prefix): what it was
    /// scoped to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeRef>,
}

/// What a watch watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Watch {
    /// These items, by id.
    Items(Vec<String>),
    /// The answer to a query.
    Query(crate::protocol::WatchQuery),
    /// One item and its detail: the listed item first, the detail as a change
    /// when it has been read.
    Detail(String),
}

/// The socket, so a caller can ask the kernel who is on the other end.
impl std::os::fd::AsRawFd for Client {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.writer.as_raw_fd()
    }
}

impl Client {
    pub fn connect(socket: &Path) -> io::Result<Self> {
        let writer = UnixStream::connect(socket)?;
        writer.set_read_timeout(Some(SILENCE))?;
        Ok(Client {
            reader: BufReader::new(writer.try_clone()?),
            pending: Vec::new(),
            backlog: Default::default(),
            writer,
            next_id: 1,
            next_gen: 1,
            explain: false,
            literal: false,
            relation: None,
            order: Order::default(),
        })
    }

    pub fn send(&mut self, request: &Request) -> io::Result<()> {
        let mut line = serde_json::to_vec(request).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)
    }

    /// The next message. Fails with [`io::ErrorKind::TimedOut`] and a message
    /// saying so if the daemon is silent for [`SILENCE`] (or what
    /// [`set_silence`](Self::set_silence) chose).
    pub fn recv(&mut self) -> io::Result<Response> {
        match self.backlog.pop_front() {
            Some(kept) => Ok(kept),
            None => read_message(&mut self.reader, &mut self.pending),
        }
    }

    /// The next message from the socket itself, for calls that wait for their
    /// own reply and put what is not theirs aside.
    fn recv_wire(&mut self) -> io::Result<Response> {
        read_message(&mut self.reader, &mut self.pending)
    }

    /// Keep a message that is a watch's (not any call's reply) for `recv`.
    fn keep(&mut self, response: Response) {
        if matches!(
            response,
            Response::Update { .. } | Response::Alive | Response::Error { watch: Some(_), .. }
        ) {
            self.backlog.push_back(response);
        }
    }

    /// Whether a message is already here, read from the socket or kept aside:
    /// then `recv` will not wait, and polling the socket would miss it.
    pub fn buffered(&self) -> bool {
        !self.backlog.is_empty() || !self.reader.buffer().is_empty()
    }

    /// Change how long silence is tolerated by [`recv`](Self::recv) and every
    /// call built on it.
    pub fn set_silence(&mut self, silence: Duration) -> io::Result<()> {
        self.writer.set_read_timeout(Some(silence))
    }

    /// Introduce ourselves; returns the daemon's hello.
    pub fn hello(&mut self, version: &str, build: &str) -> io::Result<Hello> {
        self.send(&Request::Hello(Hello {
            version: version.into(),
            protocol: PROTOCOL.into(),
            build: build.into(),
            pid: None,
        }))?;
        match self.recv()? {
            Response::Hello(h) => Ok(h),
            other => Err(io::Error::other(format!("expected hello, got {other:?}"))),
        }
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Wait for the reply carrying `id`, skipping query results.
    fn reply(&mut self, id: u64) -> io::Result<Response> {
        loop {
            let response = self.recv_wire()?;
            match &response {
                Response::Status { id: got, .. }
                | Response::Item { id: got, .. }
                | Response::Relations { id: got, .. }
                | Response::Prefixes { id: got, .. }
                | Response::Scopes { id: got, .. }
                | Response::Doctor { id: got, .. }
                | Response::ActResult { id: got, .. }
                    if *got == id =>
                {
                    return Ok(response);
                }
                Response::Error {
                    id: Some(got),
                    message,
                    ..
                } if *got == id => return Err(io::Error::other(message.clone())),
                // The daemon could not even attribute the failure to a
                // request (for example, no hello yet). Don't wait forever.
                Response::Error {
                    id: None,
                    generation: None,
                    watch: None,
                    message,
                } => return Err(io::Error::other(message.clone())),
                _ => {}
            }
            self.keep(response);
        }
    }

    pub fn status(&mut self) -> io::Result<StatusInfo> {
        let id = self.id();
        self.send(&Request::Status { id })?;
        match self.reply(id)? {
            Response::Status { info, .. } => Ok(info),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// One item by id, with its actions; `None` when no provider knows it.
    pub fn item(&mut self, item: &str) -> io::Result<Option<Item>> {
        self.item_with(item, false)
    }

    /// [`item`](Self::item), and with `detail` also what costs a read to find
    /// out (waits for it).
    pub fn item_with(&mut self, item: &str, detail: bool) -> io::Result<Option<Item>> {
        let id = self.id();
        self.send(&Request::Item {
            id,
            item: item.into(),
            detail,
        })?;
        match self.reply(id)? {
            Response::Item { item, .. } => Ok(item),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// The relations of one item; `None` when no provider knows it.
    pub fn relations(&mut self, item: &str) -> io::Result<Option<Vec<RelationInfo>>> {
        let id = self.id();
        self.send(&Request::Relations {
            id,
            item: item.into(),
        })?;
        match self.reply(id)? {
            Response::Relations { relations, .. } => Ok(relations),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// The prefix table.
    pub fn prefixes(&mut self) -> io::Result<Vec<PrefixInfo>> {
        let id = self.id();
        self.send(&Request::Prefixes { id })?;
        match self.reply(id)? {
            Response::Prefixes { prefixes, .. } => Ok(prefixes),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// The scopes a client can offer without browsing.
    pub fn scopes(&mut self) -> io::Result<Vec<ScopeInfo>> {
        let id = self.id();
        self.send(&Request::Scopes { id })?;
        match self.reply(id)? {
            Response::Scopes { scopes, .. } => Ok(scopes),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// Open a watch numbered `watch` (yours; unique on this connection) on `what`.
    /// Returns the interval in milliseconds the daemon runs it at. Its
    /// `update`s then arrive through [`recv`](Self::recv), mixed with whatever
    /// else the connection carries; each says which watch it is for.
    pub fn watch(&mut self, watch: u64, what: Watch, interval_ms: Option<u64>) -> io::Result<u64> {
        let id = self.id();
        let detail = matches!(what, Watch::Detail(_));
        let (items, query) = match what {
            Watch::Items(ids) => (Some(ids), None),
            Watch::Detail(id) => (Some(vec![id]), None),
            Watch::Query(q) => (None, Some(q)),
        };
        self.send(&Request::Watch {
            id,
            watch,
            items,
            query,
            interval_ms,
            detail,
        })?;
        loop {
            match self.recv_wire()? {
                Response::Watching {
                    id: got,
                    interval_ms,
                    ..
                } if got == id => return Ok(interval_ms),
                Response::Error {
                    id: Some(got),
                    message,
                    ..
                } if got == id => return Err(io::Error::other(message)),
                other => self.keep(other),
            }
        }
    }

    /// End a watch. An unknown number is an error.
    pub fn unwatch(&mut self, watch: u64) -> io::Result<()> {
        let id = self.id();
        self.send(&Request::Unwatch { id, watch })?;
        match self.reply(id)? {
            Response::ActResult { ok: true, .. } => Ok(()),
            Response::ActResult { error, .. } => Err(io::Error::other(
                error.unwrap_or_else(|| "no such watch".into()),
            )),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    pub fn doctor(&mut self) -> io::Result<Vec<Check>> {
        let id = self.id();
        self.send(&Request::Doctor { id })?;
        match self.reply(id)? {
            Response::Doctor { checks, .. } => Ok(checks),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// `Ok(Err(message))` means the daemon understood and said no. On success,
    /// `Some(id)` means "browse that item next" (entering a folder).
    pub fn act(
        &mut self,
        item: &str,
        action: Option<&str>,
    ) -> io::Result<Result<Option<String>, String>> {
        self.act_in(item, action, None)
    }

    /// [`act`](Self::act) with the client's own environment and working
    /// directory (see [`Context`]). `None`: the daemon uses its own.
    pub fn act_in(
        &mut self,
        item: &str,
        action: Option<&str>,
        context: Option<Context>,
    ) -> io::Result<Result<Option<String>, String>> {
        self.act_with(item, action, None, context)
    }

    /// [`act_in`](Self::act_in) on a pair: `with` is the second item.
    pub fn act_with(
        &mut self,
        item: &str,
        action: Option<&str>,
        with: Option<&str>,
        context: Option<Context>,
    ) -> io::Result<Result<Option<String>, String>> {
        let id = self.id();
        self.send(&Request::Act {
            id,
            item: item.into(),
            action: action.map(Into::into),
            with: with.map(Into::into),
            context,
        })?;
        match self.reply(id)? {
            Response::ActResult {
                ok: true, browse, ..
            } => Ok(Ok(browse)),
            Response::ActResult { error, .. } => Ok(Err(error.unwrap_or_else(|| "failed".into()))),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// Ask the daemon to rebuild itself from the current configuration.
    /// `Ok(Err(message))` means the new configuration was refused and the
    /// old one is still running.
    pub fn reload(&mut self) -> io::Result<Result<(), String>> {
        let id = self.id();
        self.send(&Request::Reload { id })?;
        match self.reply(id)? {
            Response::ActResult { ok: true, .. } => Ok(Ok(())),
            Response::ActResult { error, .. } => Ok(Err(error.unwrap_or_else(|| "failed".into()))),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    /// Take the connection apart so one thread can wait for replies while
    /// another sends requests (a frontend that must react to both a user and
    /// the daemon). The caller then picks its own query generations and
    /// request ids.
    ///
    /// The read deadline is removed: a frontend is idle between requests, so
    /// silence means nothing to the reader. The frontend watches for silence
    /// itself while it has a request in flight (see [`SILENCE`]).
    pub fn split(self) -> (Reader, Writer) {
        let _ = self.writer.set_read_timeout(None);
        (
            Reader {
                reader: self.reader,
                pending: self.pending,
            },
            Writer {
                writer: self.writer,
            },
        )
    }

    pub fn shutdown(&mut self) -> io::Result<()> {
        let id = self.id();
        self.send(&Request::Shutdown { id })?;
        self.reply(id).map(|_| ())
    }

    /// Start a query and return its generation without waiting, for frontends
    /// that stream results and supersede them.
    pub fn start_query(&mut self, text: &str) -> io::Result<u64> {
        self.start_query_in(None, text)
    }

    /// Like [`start_query`](Self::start_query), limited to one domain.
    pub fn start_query_in(&mut self, domain: Option<&str>, text: &str) -> io::Result<u64> {
        self.start_query_with(domain, None, text)
    }

    /// Send the text of the queries that follow as typed: a prefix is not
    /// expanded (see `Request::Query::literal`).
    /// Follow this relation from the `scope` of the queries that follow.
    pub fn set_relation(&mut self, relation: Option<&str>) {
        self.relation = relation.map(Into::into);
    }

    pub fn set_literal(&mut self, on: bool) {
        self.literal = on;
    }

    /// Ask for every score's parts (`--explain`) in the queries that follow.
    pub fn set_explain(&mut self, on: bool) {
        self.explain = on;
    }

    /// Choose the order of the queries that follow: `Stable` (the default, as
    /// on the wire) or `Ranked`. Ranks come back only for `Ranked`.
    pub fn set_order(&mut self, order: Order) {
        self.order = order;
    }

    /// The general form: optionally limited to a domain and/or looking inside
    /// the item `scope`.
    pub fn start_query_with(
        &mut self,
        domain: Option<&str>,
        scope: Option<&str>,
        text: &str,
    ) -> io::Result<u64> {
        let generation = self.next_gen;
        self.next_gen += 1;
        self.send(&Request::Query {
            generation,
            text: text.into(),
            domain: domain.map(Into::into),
            scope: scope.map(Into::into),
            relation: self.relation.clone(),
            explain: self.explain,
            order: self.order,
            literal: self.literal,
        })?;
        Ok(generation)
    }

    /// Run a query to completion, collecting every batch.
    pub fn query(&mut self, text: &str) -> io::Result<QueryResult> {
        self.query_in(None, text)
    }

    /// Run a query limited to one domain (or all, if `None`) to completion.
    pub fn query_in(&mut self, domain: Option<&str>, text: &str) -> io::Result<QueryResult> {
        self.query_with(domain, None, text)
    }

    /// Run a query to completion; see [`start_query_with`](Self::start_query_with).
    pub fn query_with(
        &mut self,
        domain: Option<&str>,
        scope: Option<&str>,
        text: &str,
    ) -> io::Result<QueryResult> {
        let generation = self.start_query_with(domain, scope, text)?;
        let mut items = Vec::new();
        let mut ranks = Vec::new();
        loop {
            match self.recv_wire()? {
                Response::Results {
                    generation: g,
                    items: snapshot,
                    ranks: snapshot_ranks,
                    partial,
                    done,
                    parent,
                    scope,
                } if g == generation => {
                    // A snapshot replaces the list; no `items` leaves it as it was.
                    if let Some(list) = snapshot {
                        // Ranks are present for a ranked query and absent for a
                        // stable one; when present they run in step with the items.
                        if !snapshot_ranks.is_empty() && snapshot_ranks.len() != list.len() {
                            return Err(io::Error::other(
                                "the daemon sent a list and ranks of different lengths",
                            ));
                        }
                        items = list;
                        ranks = snapshot_ranks;
                    }
                    if done {
                        return Ok(QueryResult {
                            items,
                            ranks,
                            partial,
                            parent,
                            scope,
                        });
                    }
                }
                Response::Error {
                    generation: Some(g),
                    message,
                    ..
                } if g == generation => return Err(io::Error::other(message)),
                other => self.keep(other),
            }
        }
    }
}

/// The receiving half of a [`Client`] taken apart with [`Client::split`].
pub struct Reader {
    reader: BufReader<UnixStream>,
    pending: Vec<u8>,
}

impl Reader {
    /// The next message from the daemon; an error when the connection ends.
    pub fn recv(&mut self) -> io::Result<Response> {
        read_message(&mut self.reader, &mut self.pending)
    }
}

fn read_message(reader: &mut BufReader<UnixStream>, pending: &mut Vec<u8>) -> io::Result<Response> {
    use crate::protocol::{Frame, MAX_RESPONSE, read_frame};
    match read_frame(reader, pending, MAX_RESPONSE) {
        Ok(Frame::Eof) => Err(io::ErrorKind::UnexpectedEof.into()),
        Ok(Frame::Line) => {
            let message = serde_json::from_slice(pending).map_err(io::Error::other);
            pending.clear();
            message
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            let waited = reader
                .get_ref()
                .read_timeout()
                .ok()
                .flatten()
                .map_or_else(String::new, |d| {
                    format!(" for {} s", d.as_secs_f32().round())
                });
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the daemon has not answered{waited}; it may be stuck. \
                     Run `manifold doctor`, or stop it and try again"
                ),
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            pending.clear();
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the daemon sent a {e}"),
            ))
        }
        Err(e) => Err(e),
    }
}

/// The sending half of a [`Client`] taken apart with [`Client::split`].
pub struct Writer {
    writer: UnixStream,
}

impl Writer {
    pub fn send(&mut self, request: &Request) -> io::Result<()> {
        let mut line = serde_json::to_vec(request).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)
    }
}
