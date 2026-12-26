//! Wire messages: newline-delimited JSON over a Unix socket.
//!
//! **Unstable** until 1.0. Every message is one JSON object on one line with
//! a `"type"` field. Requests other than `query` carry a client-chosen `id`
//! that the reply echoes. A `query` carries a `gen` (generation), increasing
//! per connection, which its replies echo; a newer query on the same
//! connection cancels the older one.

use crate::model::{Context, Item};
use serde::{Deserialize, Serialize};

/// Protocol name and stability marker, exchanged in every hello.
pub const PROTOCOL: &str = "0-unstable.7";

/// The longest request line the daemon reads, in bytes (without the newline).
/// A longer one is answered with an `error` and the connection is closed: a cut
/// line cannot be resynchronised.
pub const MAX_REQUEST: usize = 1 << 20;

/// The longest response line a client reads (a full 5000-item snapshot is about
/// 3 MB). A longer one ends the connection with an error that says so.
pub const MAX_RESPONSE: usize = 32 << 20;

/// What [`read_frame`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// `buf` now holds one whole line, without its newline.
    Line,
    /// The stream ended with nothing pending.
    Eof,
}

/// Read one newline-ended line into `buf`, never holding more than `limit`
/// bytes of it. A longer line is an `InvalidData` error (the rest of it is left
/// unread; close the connection). A stream that ends in the middle of a line
/// is `UnexpectedEof`: a message is complete only with its newline. If a read fails or times out half-way through a
/// line, what was read stays in `buf`, so calling again with the same `buf`
/// carries on where it stopped.
pub fn read_frame<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<Frame> {
    loop {
        let available = match reader.fill_buf() {
            Ok(a) => a,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            // The stream ended: cleanly between lines, or in the middle of one.
            return if buf.is_empty() {
                Ok(Frame::Eof)
            } else {
                Err(std::io::ErrorKind::UnexpectedEof.into())
            };
        }
        let (take, found) = match available.iter().position(|b| *b == b'\n') {
            Some(at) => (at, true),
            None => (available.len(), false),
        };
        if buf.len() + take > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("message too large (limit {limit} bytes)"),
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take + usize::from(found));
        if found {
            return Ok(Frame::Line);
        }
    }
}

/// Sent by both sides first. The daemon fills in `pid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: String,
    pub protocol: String,
    /// Identifies the exact build (a hash of the executable's contents). Two
    /// builds with the same version but different code have different ids, so
    /// a reinstall replaces a stale daemon even when the version is unchanged.
    /// Empty from a client that does not send one.
    #[serde(default)]
    pub build: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello(Hello),
    Query {
        #[serde(rename = "gen")]
        generation: u64,
        text: String,
        /// Limit the question to one domain (for example `apps`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain: Option<String>,
        /// Look inside the item with this id (a folder).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        /// Follow this relation from `scope`: the answer is what it leads to
        /// (`manifold related` lists an item's relations). Without it `scope`
        /// means "inside this item", as ever.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relation: Option<String>,
        /// Also say how each score was made up (`parts` in each rank).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        explain: bool,
        /// `stable` (the default when absent) or `ranked`; see
        /// [`Order`](crate::rank::Order). Ranks are sent only for `ranked`.
        #[serde(default)]
        order: crate::rank::Order,
        /// Match `text` exactly as typed: a prefix at its start (`>`) is not
        /// expanded into a scope. The same effect as the prefix has, asked for
        /// by name in the other direction; it changes nothing when the query
        /// has a `scope` or a `domain`, which never expand a prefix.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        literal: bool,
    },
    /// `action` defaults to the item's default action (the one it declares as
    /// default; an item with none needs `action` named).
    Act {
        id: u64,
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        /// The second item, for an action that is on a pair (its `with` names
        /// the relation the choices come from). The core checks it is one of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        with: Option<String>,
        /// What the client knew when it acted: its environment and working
        /// directory. Absent: the daemon uses its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Context>,
    },
    Status {
        id: u64,
    },
    Doctor {
        id: u64,
    },
    /// Rebuild what the daemon is made of from the current configuration.
    /// Answered with an `act_result`: `ok`, or `error` (the old setup stays).
    Reload {
        id: u64,
    },
    Shutdown {
        id: u64,
    },
    /// Fetch one item by id, with its actions (what `act` would resolve).
    /// Answered with `item`.
    Item {
        id: u64,
        item: String,
        /// Also read what costs a read to find out (a file's content type,
        /// an image's size). The answer waits for it, within the daemon's
        /// limits on such reads. Default false.
        #[serde(default, skip_serializing_if = "is_false")]
        detail: bool,
    },
    /// The relations of one item: name, label, and whether the item holds the
    /// answer (`stored`) or the daemon asks (`queried`). Answered with
    /// `relations`.
    Relations {
        id: u64,
        item: String,
    },
    /// The prefix table. Answered with `prefixes`.
    Prefixes {
        id: u64,
    },
    /// The scopes a client can offer without browsing. Answered with `scopes`.
    Scopes {
        id: u64,
    },
    /// Keep a question open and be told when its answer changes. Exactly one of
    /// `items` and `query`. Answered with `watching`, then `update`s (the first
    /// is the whole baseline) until `unwatch` or the connection ends. `watch`
    /// is the client's own number for it, unique on this connection; a client
    /// may have many watches at once, and queries (`gen`) never touch them.
    Watch {
        id: u64,
        watch: u64,
        /// Watch these items by id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        items: Option<Vec<String>>,
        /// Watch the answer to a query.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<WatchQuery>,
        /// The slowest rate the client needs, in milliseconds (default 1000,
        /// least 100). The daemon never sends faster.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
        /// With exactly one item in `items`: also its detail. The first update
        /// is the item as listed; the detail arrives as a `changed` when it
        /// has been read. Not for a query.
        #[serde(default, skip_serializing_if = "is_false")]
        detail: bool,
    },
    /// End a watch. Answered with an `act_result`.
    Unwatch {
        id: u64,
        watch: u64,
    },
}

/// The question a query watch repeats: the fields of `query`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchQuery {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    #[serde(default)]
    pub order: crate::rank::Order,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub literal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello(Hello),
    /// The results of a query. `items`, when present, is the *whole* ranked
    /// list, best first, and replaces whatever the client held for this
    /// generation: a client shows it as sent and never sorts or merges. `ranks`
    /// runs in parallel with `items` (same length). A message without `items`
    /// (a heartbeat, or the end of a query whose list did not change since the
    /// last snapshot) leaves the list as it is. `done` ends the generation and
    /// says whether results were `partial` (more existed, the search was cut
    /// short).
    Results {
        #[serde(rename = "gen")]
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        items: Option<Vec<Item>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ranks: Vec<WireRank>,
        partial: bool,
        done: bool,
        /// On the final message of a scoped query: the scope's parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        /// On the final message of a scoped query (sent that way, or turned
        /// into one by a prefix): the item it was scoped to, so a client need
        /// not look it up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<ScopeRef>,
    },
    ActResult {
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Show what is inside this item next (entering a folder).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browse: Option<String>,
    },
    Status {
        id: u64,
        #[serde(flatten)]
        info: StatusInfo,
    },
    Doctor {
        id: u64,
        checks: Vec<Check>,
    },
    /// The answer to `item`: the item, or `null` when no provider knows the id.
    Item {
        id: u64,
        item: Option<Item>,
    },
    /// The answer to `relations`: `null` when no provider knows the item.
    Relations {
        id: u64,
        relations: Option<Vec<RelationInfo>>,
    },
    Prefixes {
        id: u64,
        prefixes: Vec<PrefixInfo>,
    },
    Scopes {
        id: u64,
        scopes: Vec<ScopeInfo>,
    },
    /// A watch was accepted: the interval it runs at (the one asked for, not
    /// below the daemon's least). Its `update`s follow.
    Watching {
        id: u64,
        watch: u64,
        interval_ms: u64,
    },
    /// What changed in a watch since its last `update`. `seq` is 1 for the
    /// first, which is the whole baseline: everything there is, as `changed`
    /// (and ids asked for that nothing knows, as `removed`). Nothing is sent
    /// when nothing changed.
    Update {
        watch: u64,
        seq: u64,
        /// Items that are new or whose value changed, with their actions.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<Changed>,
        /// Ids that were there and are not any more.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed: Vec<String>,
        /// A query watch: all the ids, in list order, when which ids are there
        /// or their order changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        order: Option<Vec<String>>,
        /// A query watch's list was cut short.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        partial: bool,
    },
    /// Sent on a connection that has watches whenever nothing else has been sent
    /// for [`ALIVE`] seconds, so silence means a stuck daemon, not a steady value.
    Alive,
    /// A request the daemon could not understand or accept. With `watch`, that
    /// watch is over.
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default, rename = "gen", skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        watch: Option<u64>,
        message: String,
    },
}

/// An item in an `update`, with its rank when the watch is a `ranked` query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Changed {
    pub item: Item,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<WireRank>,
}

/// Seconds of silence after which a connection with watches gets `alive`.
pub const ALIVE: u64 = 2;

/// One prefix as the daemon holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixInfo {
    /// Stable name, what configuration refers to to rebind or remove it.
    pub name: String,
    /// The text in force; `null` when configuration removed the prefix.
    pub text: Option<String>,
    /// What the plugin registered it as.
    pub default_text: String,
    /// The id of the item a query with this prefix is scoped to.
    pub scope: String,
    /// That item's label, when a provider can resolve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// The plugin that registered the prefix.
    pub provider: String,
    /// `default` or `configured` (rebound or removed by configuration).
    pub source: String,
    pub removed: bool,
}

/// One relation of an item, as `relations` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationInfo {
    pub name: String,
    pub label: String,
    /// `stored` (the item holds its one answer) or `queried`.
    pub kind: String,
}

/// A place a query can be scoped to (`scope` on a query), discoverable
/// without browsing. Prefixes are one way to name a scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeInfo {
    pub id: String,
    pub label: String,
    pub domain: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// The plugin that offers it.
    pub provider: String,
    /// The prefix texts in force that name it (possibly none).
    pub prefixes: Vec<String>,
}

/// Where one result stands, as sent with a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRank {
    /// Explicit section number; counts only for a scoped query.
    pub group: u32,
    /// How the query matched, 1 (the name is the query) and up; 0 when
    /// nothing was typed. Compared before the score.
    pub class: u8,
    /// Compared between results of the same class.
    pub score: i32,
    /// What the score is made of; only when the query asked to `explain`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<WirePart>,
}

/// One part of a score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePart {
    pub what: String,
    pub points: i32,
    pub note: String,
}

impl WireRank {
    pub fn from_rank(rank: &crate::rank::Rank, explain: bool) -> Self {
        WireRank {
            group: rank.group,
            class: rank.class.0,
            score: rank.score,
            parts: if explain {
                rank.parts()
                    .into_iter()
                    .map(|p| WirePart {
                        what: p.what.into(),
                        points: p.points,
                        note: p.note,
                    })
                    .collect()
            } else {
                Vec::new()
            },
        }
    }
}

/// The id and label of the item a query was scoped to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRef {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub pid: u32,
    pub version: String,
    pub uptime_s: u64,
    /// Connected clients, including the one asking.
    pub clients: usize,
    /// Watches running, on every connection.
    #[serde(default)]
    pub watches: usize,
    pub components: Vec<Component>,
}

/// A registered provider, adapter or integrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Component {
    pub role: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Ok,
    Missing,
    Degraded,
}

/// One line of `manifold doctor`: what was looked for, what was found, and
/// what its absence costs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
}

impl Check {
    pub fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Check {
            name: name.into(),
            state: CheckState::Ok,
            detail: detail.into(),
            cost: None,
        }
    }

    pub fn missing(
        name: impl Into<String>,
        detail: impl Into<String>,
        cost: impl Into<String>,
    ) -> Self {
        Check {
            name: name.into(),
            state: CheckState::Missing,
            detail: detail.into(),
            cost: Some(cost.into()),
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_as_use_is_on_the_wire_only_when_false_and_defaults_to_true() {
        let plain = serde_json::to_value(crate::Action::new("run", "Run")).unwrap();
        assert!(plain.get("counts_as_use").is_none(), "{plain}");
        let quiet = serde_json::to_value(crate::Action::new("stop", "Stop").not_a_use()).unwrap();
        assert_eq!(quiet["counts_as_use"], false);
        // An action from a client or daemon that never heard of the field.
        let old: crate::Action = serde_json::from_str(r#"{"id":"x","label":"X"}"#).unwrap();
        assert!(old.counts_as_use);
    }

    /// A reader that hands out its pieces one read at a time, failing with
    /// `WouldBlock` where a piece is `None` (a read timeout).
    struct Pieces(std::collections::VecDeque<Option<Vec<u8>>>);

    impl std::io::Read for Pieces {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(None) => Err(std::io::ErrorKind::WouldBlock.into()),
                Some(Some(bytes)) => {
                    out[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
            }
        }
    }

    #[test]
    fn a_frame_is_one_line_bounded_and_survives_a_timeout_half_way() {
        let mut reader = std::io::BufReader::new(Pieces(
            [
                Some(b"{\"a\":".to_vec()),
                None, // the read timed out in the middle of a line
                Some(b"1}\nsecond\n".to_vec()),
                Some(b"no newline".to_vec()),
            ]
            .into(),
        ));
        let mut buf = Vec::new();
        let first = read_frame(&mut reader, &mut buf, 100).unwrap_err();
        assert_eq!(first.kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(buf, b"{\"a\":", "what was read stays");
        assert_eq!(read_frame(&mut reader, &mut buf, 100).unwrap(), Frame::Line);
        assert_eq!(buf, b"{\"a\":1}");
        buf.clear();
        assert_eq!(read_frame(&mut reader, &mut buf, 100).unwrap(), Frame::Line);
        assert_eq!(buf, b"second");
        buf.clear();
        // A stream that ends in the middle of a line is an error, not a line.
        let e = read_frame(&mut reader, &mut buf, 100).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
        buf.clear();
        assert_eq!(read_frame(&mut reader, &mut buf, 100).unwrap(), Frame::Eof);
    }

    #[test]
    fn a_line_over_the_limit_is_refused_without_being_held() {
        let long = vec![b'x'; 5000];
        let mut line = long.clone();
        line.push(b'\n');
        for limit in [4999, 100, 0] {
            let mut reader = std::io::BufReader::with_capacity(64, &line[..]);
            let mut buf = Vec::new();
            let e = read_frame(&mut reader, &mut buf, limit).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
            assert!(
                e.to_string().contains(&format!("limit {limit} bytes")),
                "{e}"
            );
            assert!(buf.len() <= limit, "held {} bytes over {limit}", buf.len());
        }
        // Exactly the limit is fine.
        let mut reader = std::io::BufReader::with_capacity(64, &line[..]);
        let mut buf = Vec::new();
        assert_eq!(
            read_frame(&mut reader, &mut buf, 5000).unwrap(),
            Frame::Line
        );
        assert_eq!(buf, long);
    }

    #[test]
    fn wire_shapes_are_what_the_docs_say() {
        let q: Request = serde_json::from_str(r#"{"type":"query","gen":7,"text":"fire"}"#).unwrap();
        assert_eq!(
            q,
            Request::Query {
                generation: 7,
                text: "fire".into(),
                domain: None,
                scope: None,
                relation: None,
                explain: false,
                order: crate::rank::Order::Stable,
                literal: false,
            }
        );
        // `literal` is absent unless true, and read as false when absent.
        let sent = |literal| {
            serde_json::to_value(Request::Query {
                generation: 1,
                text: ">x".into(),
                domain: None,
                scope: None,
                relation: None,
                explain: false,
                order: crate::rank::Order::Stable,
                literal,
            })
            .unwrap()
        };
        assert!(sent(false).get("literal").is_none(), "{}", sent(false));
        assert_eq!(sent(true)["literal"], true);
        let a: Request = serde_json::from_str(r#"{"type":"act","id":3,"item":"x"}"#).unwrap();
        assert!(matches!(a, Request::Act { action: None, .. }));

        let s = Response::Status {
            id: 4,
            info: StatusInfo {
                pid: 1,
                version: "v".into(),
                uptime_s: 2,
                clients: 1,
                watches: 0,
                components: vec![],
            },
        };
        let v: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "status");
        assert_eq!(v["id"], 4);
        assert_eq!(v["pid"], 1);
        assert_eq!(serde_json::from_value::<Response>(v).unwrap(), s);
    }
}
