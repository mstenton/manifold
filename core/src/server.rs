//! The daemon's server: accepts clients on a Unix socket and answers them.
//!
//! One thread reads each connection. Queries and actions run on their own
//! threads so a slow one never blocks the next request from that client.
//! Everything a client does is held in that connection's `ClientState`;
//! the only things shared between clients are the [`Engine`] (read-only; a
//! reload swaps in a whole new one) and counters.

use crate::engine::{Engine, Target};
use crate::model::Item;
use crate::plugin::{Cancel, Outcome, Registry};
use crate::protocol::{
    ALIVE, Changed, Check, Frame, Hello, MAX_REQUEST, PROTOCOL, Request, Response, StatusInfo,
    WireRank, read_frame,
};
use crate::watch::{Event, Hub, MIN_INTERVAL, WatchHandle};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const SOCKET_NAME: &str = "manifold.sock";

/// Identity of this daemon, filled in by the binary.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub version: String,
    /// Identifies the exact build; see [`Hello::build`].
    pub build: String,
}

/// Create the runtime directory (mode 0700) if needed.
pub fn prepare_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Bind the socket (mode 0600) in `dir`, replacing a stale one. The caller
/// must already hold whatever lock says it is the only daemon.
pub fn bind(dir: &Path) -> io::Result<UnixListener> {
    prepare_dir(dir)?;
    let path = dir.join(SOCKET_NAME);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// How the daemon rebuilds itself on `reload`: a function that builds a
/// fresh [`Registry`] from the current configuration, or says why it can't.
pub type Rebuild = Box<dyn Fn() -> Result<Registry, String> + Send + Sync>;

/// What `serve` needs beyond the registry. The default can't reload.
#[derive(Default)]
pub struct Reload {
    /// Builds the replacement registry. `None`: reloading is refused.
    pub rebuild: Option<Rebuild>,
    /// Why the registry given to `serve` is not what was asked for (for
    /// example a broken config file that was replaced by defaults). Shown by
    /// `doctor` until a reload succeeds.
    pub problem: Option<String>,
}

struct Shared {
    /// The current engine. Queries and actions clone the `Arc` and keep using
    /// the engine they started with; a reload only changes what the *next*
    /// request gets. The old one is dropped when its last user finishes.
    engine: Arc<RwLock<Arc<Engine>>>,
    /// Runs every connection's watches.
    hub: Hub,
    reload: Reload,
    problem: Mutex<Option<String>>,
    reloading: Mutex<()>,
    info: ServerInfo,
    socket_path: PathBuf,
    started: Instant,
    clients: AtomicUsize,
    shutdown: AtomicBool,
    /// Actions in flight. A shutdown stops admitting new ones and waits for
    /// these, so what an action started is registered before the daemon's owner
    /// stops what it owns.
    actions: Arc<Admission>,
    options: Options,
}

/// How long a shutdown waits for actions already running to finish.
pub const ACTIONS_GRACE: Duration = Duration::from_secs(5);

/// Counts actions in flight, and refuses new ones once closed.
struct Admission {
    state: Mutex<(bool, usize)>,
    idle: Condvar,
}

impl Admission {
    fn new() -> Arc<Self> {
        Arc::new(Admission {
            state: Mutex::new((false, 0)),
            idle: Condvar::new(),
        })
    }

    /// A place for one action, or `None` once shutdown has begun.
    fn admit(self: &Arc<Self>) -> Option<Admitted> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 {
            return None;
        }
        state.1 += 1;
        Some(Admitted(Arc::clone(self)))
    }

    /// From now on, `admit` says no.
    fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0 = true;
    }

    /// Wait until no action is in flight, or `limit` passes. Whether it is idle.
    fn wait_idle(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.1 > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self
                .idle
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// One admitted action; dropping it says it is finished.
struct Admitted(Arc<Admission>);

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.1 -= 1;
        self.0.idle.notify_all();
    }
}

/// How long a write to a client may make no progress before the client is
/// treated as gone (see [`Options::write_deadline`]).
pub const WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// Tunables of a server; the defaults are what the daemon runs with.
#[derive(Debug, Clone)]
pub struct Options {
    /// A write to a client that makes no progress for this long fails, and the
    /// connection is dropped: its query is cancelled, nothing more is sent, and
    /// what it held is freed. A client that stops reading cannot hold a thread
    /// (or the lock the heartbeat needs) forever.
    pub write_deadline: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            write_deadline: WRITE_DEADLINE,
        }
    }
}

/// Serve until a client sends `shutdown`. Removes the socket on the way out.
pub fn serve(registry: Registry, info: ServerInfo, listener: UnixListener) -> io::Result<()> {
    serve_with(registry, Reload::default(), info, listener)
}

/// Like [`serve`], with a way to rebuild the registry on `reload`.
pub fn serve_with(
    registry: Registry,
    reload: Reload,
    info: ServerInfo,
    listener: UnixListener,
) -> io::Result<()> {
    serve_options(registry, reload, info, listener, Options::default())
}

/// Like [`serve_with`], with explicit [`Options`].
pub fn serve_options(
    registry: Registry,
    mut reload: Reload,
    info: ServerInfo,
    listener: UnixListener,
    options: Options,
) -> io::Result<()> {
    let socket_path = listener
        .local_addr()?
        .as_pathname()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("listener has no path"))?;
    let engine = Arc::new(RwLock::new(Arc::new(Engine::new(registry))));
    let hub = Hub::new({
        let engine = Arc::clone(&engine);
        move || Arc::clone(&engine.read().unwrap_or_else(|e| e.into_inner()))
    });
    hub.attach(&engine.read().unwrap_or_else(|e| e.into_inner()));
    let shared = Arc::new(Shared {
        engine,
        hub,
        problem: Mutex::new(reload.problem.take()),
        reload,
        reloading: Mutex::new(()),
        info,
        socket_path: socket_path.clone(),
        started: Instant::now(),
        clients: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
        actions: Admission::new(),
        options,
    });
    for stream in listener.incoming() {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(stream) = stream {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || handle(shared, stream));
        }
    }
    let _ = std::fs::remove_file(&socket_path);
    // An action that was admitted before the shutdown finishes, and registers
    // whatever it started, before the caller (which stops what it owns) goes on.
    shared.actions.wait_idle(ACTIONS_GRACE);
    Ok(())
}

impl Shared {
    fn engine(&self) -> Arc<Engine> {
        Arc::clone(&self.engine.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Build a new registry and, only if that worked, swap it in. A failed
    /// reload changes nothing but the problem `doctor` reports.
    fn reload(&self) -> Result<(), String> {
        let _one_at_a_time = self.reloading.lock().unwrap_or_else(|e| e.into_inner());
        let rebuilt = match &self.reload.rebuild {
            Some(rebuild) => rebuild(),
            None => Err("this daemon cannot reload".into()),
        };
        let mut problem = self.problem.lock().unwrap_or_else(|e| e.into_inner());
        match rebuilt {
            Ok(registry) => {
                let engine = Arc::new(Engine::new(registry));
                // The new providers get their bells before anything can ask them,
                // and every watch looks again.
                self.hub.attach(&engine);
                *self.engine.write().unwrap_or_else(|e| e.into_inner()) = engine;
                self.hub.reloaded();
                *problem = None;
                Ok(())
            }
            Err(e) => {
                *problem = Some(e.clone());
                Err(e)
            }
        }
    }

    fn problem(&self) -> Option<String> {
        self.problem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Shared handle for writing one reply line at a time to a client.
///
/// A write that fails, or makes no progress for the write deadline, leaves a
/// line half sent: the connection is *broken*. The socket is shut down (which
/// ends the reading thread, which cancels the client's query), and every later
/// send returns false at once instead of queueing behind a client that is not
/// reading.
#[derive(Clone)]
struct Writer(Arc<WriterInner>);

struct WriterInner {
    stream: Mutex<UnixStream>,
    broken: AtomicBool,
    /// When a line last went out whole.
    last_sent: Mutex<Instant>,
}

impl Writer {
    fn new(stream: UnixStream, deadline: Duration) -> io::Result<Self> {
        stream.set_write_timeout(Some(deadline))?;
        Ok(Writer(Arc::new(WriterInner {
            stream: Mutex::new(stream),
            broken: AtomicBool::new(false),
            last_sent: Mutex::new(Instant::now()),
        })))
    }

    fn broken(&self) -> bool {
        self.0.broken.load(Ordering::SeqCst)
    }

    /// Drop the connection: nothing more is sent, and the reader wakes.
    fn break_connection(&self) {
        self.0.broken.store(true, Ordering::SeqCst);
        let stream = self.0.stream.lock().unwrap_or_else(|e| e.into_inner());
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    /// How long nothing has been sent.
    fn idle(&self) -> Duration {
        self.0
            .last_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    /// Whether the line went out whole.
    fn send(&self, response: &Response) -> bool {
        let mut line = serde_json::to_vec(response).expect("responses always serialise");
        line.push(b'\n');
        let mut stream = self.0.stream.lock().unwrap_or_else(|e| e.into_inner());
        // Checked under the lock: a sender that waited for a stalled write sees
        // the connection broken as soon as it gets in.
        if self.broken() {
            return false;
        }
        if stream.write_all(&line).is_ok() {
            *self.0.last_sent.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            return true;
        }
        self.0.broken.store(true, Ordering::SeqCst);
        let _ = stream.shutdown(std::net::Shutdown::Both);
        false
    }
}

/// Everything one client owns. Nothing here is visible to another client.
struct ClientState {
    greeted: bool,
    latest_gen: u64,
    current: Option<Cancel>,
    /// Set when the connection closes: what is still being looked up for it
    /// (`item`, `doctor`, `prefixes`, `scopes`) stops.
    connection: Cancel,
    /// How many of those are running now.
    lookups: Arc<AtomicUsize>,
    /// The watches this client has open, by its own number for them. Dropping
    /// one ends it, so a connection that closes ends them all.
    watches: std::collections::HashMap<u64, WatchHandle>,
    /// Says `alive` while there are watches and nothing else is being sent.
    beat: Option<Beat>,
}

/// The most watches one connection may have.
pub const MAX_WATCHES_PER_CONNECTION: usize = 64;

/// The thread that sends `alive` on a connection with watches, whenever
/// nothing has gone out for [`ALIVE`] seconds. It ends when dropped.
struct Beat(Arc<(Mutex<bool>, Condvar)>);

impl Beat {
    fn start(writer: &Writer) -> Beat {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let (thread_stop, writer) = (Arc::clone(&stop), writer.clone());
        std::thread::spawn(move || {
            let every = Duration::from_secs(ALIVE);
            let (flag, wake) = &*thread_stop;
            let mut stopped = flag.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *stopped || writer.broken() {
                    return;
                }
                let wait = every.saturating_sub(writer.idle());
                if wait.is_zero() {
                    if !writer.send(&Response::Alive) {
                        return;
                    }
                    continue;
                }
                stopped = wake
                    .wait_timeout(stopped, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        });
        Beat(stop)
    }
}

impl Drop for Beat {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.1.notify_all();
    }
}

struct ClientCount<'a>(&'a AtomicUsize);

impl<'a> ClientCount<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        ClientCount(counter)
    }
}

impl Drop for ClientCount<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle(shared: Arc<Shared>, stream: UnixStream) {
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let Ok(writer) = Writer::new(write_half, shared.options.write_deadline) else {
        return;
    };
    let _count = ClientCount::new(&shared.clients);
    let mut state = ClientState {
        greeted: false,
        latest_gen: 0,
        current: None,
        connection: Cancel::new(),
        lookups: Arc::new(AtomicUsize::new(0)),
        watches: Default::default(),
        beat: None,
    };

    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match read_frame(&mut reader, &mut line, MAX_REQUEST) {
            Ok(Frame::Line) => {}
            Ok(Frame::Eof) => break,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // A cut line cannot be resynchronised: say so, then close.
                writer.send(&error(
                    None,
                    None,
                    format!("request too large (limit {MAX_REQUEST} bytes)"),
                ));
                writer.break_connection();
                break;
            }
            Err(_) => break,
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let request: Request = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => {
                writer.send(&error(None, None, format!("bad request: {e}")));
                continue;
            }
        };
        if !handle_request(&shared, &writer, &mut state, request) {
            break;
        }
    }
    // The client went away: stop its work.
    if let Some(cancel) = state.current.take() {
        cancel.cancel();
    }
    state.connection.cancel();
}

/// How many `item`, `doctor`, `prefixes` and `scopes` requests one connection
/// may have running at once.
pub const MAX_LOOKUPS_PER_CONNECTION: usize = 16;

/// Run `work` for request `id` on its own thread, so the connection keeps
/// answering (unwatch, a newer query) while it runs. `work` gets the
/// connection's cancel and returns the response; nothing is sent if the
/// connection went away meanwhile.
fn lookup_thread(
    shared: &Arc<Shared>,
    writer: &Writer,
    state: &ClientState,
    id: u64,
    work: impl FnOnce(&Shared, &Cancel) -> Response + Send + 'static,
) -> bool {
    if state.lookups.fetch_add(1, Ordering::SeqCst) >= MAX_LOOKUPS_PER_CONNECTION {
        state.lookups.fetch_sub(1, Ordering::SeqCst);
        return writer.send(&error(
            Some(id),
            None,
            format!(
                "too many requests in flight on this connection (the limit is {MAX_LOOKUPS_PER_CONNECTION})"
            ),
        ));
    }
    let (shared, writer) = (Arc::clone(shared), writer.clone());
    let (cancel, running) = (state.connection.clone(), Arc::clone(&state.lookups));
    std::thread::spawn(move || {
        let response = work(&shared, &cancel);
        running.fetch_sub(1, Ordering::SeqCst);
        if !cancel.is_cancelled() {
            writer.send(&response);
        }
    });
    true
}

fn error(id: Option<u64>, generation: Option<u64>, message: String) -> Response {
    Response::Error {
        id,
        generation,
        watch: None,
        message,
    }
}

/// Returns false when the connection should close.
fn handle_request(
    shared: &Arc<Shared>,
    writer: &Writer,
    state: &mut ClientState,
    request: Request,
) -> bool {
    if !state.greeted && !matches!(request, Request::Hello(_)) {
        return writer.send(&error(None, None, "send hello first".into()));
    }
    match request {
        Request::Hello(_) => {
            state.greeted = true;
            writer.send(&Response::Hello(Hello {
                version: shared.info.version.clone(),
                protocol: PROTOCOL.into(),
                build: shared.info.build.clone(),
                pid: Some(std::process::id()),
            }))
        }
        Request::Query {
            generation,
            text,
            domain,
            scope,
            relation,
            explain,
            order,
            literal,
        } => {
            if explain && order != crate::rank::Order::Ranked {
                return writer.send(&error(
                    None,
                    Some(generation),
                    "explain needs order=ranked: a stable query has no ranks".into(),
                ));
            }
            if generation <= state.latest_gen {
                return writer.send(&error(
                    None,
                    Some(generation),
                    format!("generation must increase (latest is {})", state.latest_gen),
                ));
            }
            state.latest_gen = generation;
            if let Some(old) = state.current.take() {
                old.cancel();
            }
            let cancel = Cancel::new();
            state.current = Some(cancel.clone());
            let (shared, writer) = (Arc::clone(shared), writer.clone());
            std::thread::spawn(move || {
                let target = QueryTarget {
                    text: &text,
                    domain: domain.as_deref(),
                    scope: scope.as_deref(),
                    relation: relation.as_deref(),
                    explain,
                    order,
                    literal,
                };
                run_query(&shared, &writer, generation, &target, &cancel);
            });
            true
        }
        Request::Act {
            id,
            item,
            action,
            with,
            context,
        } => {
            let Some(admitted) = shared.actions.admit() else {
                return writer.send(&Response::ActResult {
                    id,
                    ok: false,
                    error: Some("the daemon is shutting down".into()),
                    browse: None,
                });
            };
            let (shared, writer) = (Arc::clone(shared), writer.clone());
            std::thread::spawn(move || {
                let _admitted = admitted;
                let result = shared.engine().act_with(
                    &item,
                    action.as_deref(),
                    with.as_deref(),
                    &context.unwrap_or_default(),
                );
                let (browse, error) = match result {
                    Ok(Outcome::Browse(target)) => (Some(target), None),
                    Ok(Outcome::Done) => (None, None),
                    Err(e) => (None, Some(e)),
                };
                writer.send(&Response::ActResult {
                    id,
                    ok: error.is_none(),
                    error,
                    browse,
                });
            });
            true
        }
        Request::Status { id } => writer.send(&Response::Status {
            id,
            info: StatusInfo {
                pid: std::process::id(),
                version: shared.info.version.clone(),
                uptime_s: shared.started.elapsed().as_secs(),
                clients: shared.clients.load(Ordering::SeqCst),
                watches: shared.hub.watches(),
                components: shared.engine().components(),
            },
        }),
        Request::Doctor { id } => lookup_thread(shared, writer, state, id, move |shared, _| {
            let mut checks = vec![Check::ok(
                "socket",
                shared.socket_path.display().to_string(),
            )];
            checks.push(version_check(&shared.info.version, &shared.info.build));
            if let Some(problem) = shared.problem() {
                checks.push(Check {
                    name: "reload".into(),
                    state: crate::protocol::CheckState::Degraded,
                    detail: format!("{problem}; still running what was loaded before"),
                    cost: Some("changes to the configuration have not taken effect".into()),
                });
            }
            checks.push(Check::ok(
                "watches",
                format!("{} open", shared.hub.watches()),
            ));
            checks.extend(shared.engine().doctor());
            Response::Doctor { id, checks }
        }),
        Request::Reload { id } => {
            let (shared, writer) = (Arc::clone(shared), writer.clone());
            std::thread::spawn(move || {
                let error = shared.reload().err();
                writer.send(&Response::ActResult {
                    id,
                    ok: error.is_none(),
                    error,
                    browse: None,
                });
            });
            true
        }
        Request::Item { id, item, detail } => {
            lookup_thread(shared, writer, state, id, move |shared, cancel| {
                let engine = shared.engine();
                let found = if detail {
                    engine.item_detailed(&item, cancel)
                } else {
                    engine.item_cancellable(&item, cancel)
                };
                match found {
                    Ok(item) => Response::Item { id, item },
                    Err(message) => error(Some(id), None, message),
                }
            })
        }
        Request::Relations { id, item } => lookup_thread(
            shared,
            writer,
            state,
            id,
            move |shared, cancel| match shared.engine().relations_of(&item, cancel) {
                Ok(relations) => Response::Relations { id, relations },
                Err(message) => error(Some(id), None, message),
            },
        ),
        Request::Prefixes { id } => lookup_thread(shared, writer, state, id, move |shared, _| {
            Response::Prefixes {
                id,
                prefixes: shared.engine().prefix_table(),
            }
        }),
        Request::Scopes { id } => lookup_thread(shared, writer, state, id, move |shared, _| {
            Response::Scopes {
                id,
                scopes: shared.engine().scope_table(),
            }
        }),
        Request::Watch {
            id,
            watch,
            items,
            query,
            interval_ms,
            detail,
        } => {
            let refuse = |message: String| {
                writer.send(&Response::Error {
                    id: Some(id),
                    generation: None,
                    watch: Some(watch),
                    message,
                })
            };
            // A watch that ended by itself no longer holds its number.
            state.watches.retain(|_, h| !h.finished());
            if state.watches.contains_key(&watch) {
                return refuse(format!("watch {watch} is already open on this connection"));
            }
            if state.watches.len() >= MAX_WATCHES_PER_CONNECTION {
                return refuse(format!(
                    "too many watches on this connection (the limit is {MAX_WATCHES_PER_CONNECTION})"
                ));
            }
            let target = match (items, query) {
                (Some(mut ids), None) if detail => {
                    if ids.len() != 1 {
                        return refuse("detail is for one watched item".into());
                    }
                    Target::Detail(ids.remove(0))
                }
                (Some(ids), None) => Target::Items(ids),
                (None, Some(_)) if detail => {
                    return refuse("detail is for one watched item, not a query".into());
                }
                (None, Some(q)) => Target::Query(crate::engine::WatchQuery {
                    text: q.text,
                    domain: q.domain,
                    scope: q.scope,
                    relation: q.relation,
                    order: q.order,
                    literal: q.literal,
                }),
                _ => return refuse("a watch needs exactly one of items and query".into()),
            };
            let interval = Duration::from_millis(interval_ms.unwrap_or(1000)).max(MIN_INTERVAL);
            // `watching` goes out before the first update: the sender waits here.
            let gate = Arc::new(Mutex::new(()));
            let held = gate.lock().unwrap_or_else(|e| e.into_inner());
            let sender = {
                let (gate, writer) = (Arc::clone(&gate), writer.clone());
                move |event: Event| {
                    let _ordered = gate.lock().unwrap_or_else(|e| e.into_inner());
                    match event {
                        Event::Update(u) => writer.send(&Response::Update {
                            watch,
                            seq: u.seq,
                            changed: u
                                .changed
                                .into_iter()
                                .map(|c| Changed {
                                    // The same row a query result is: one shape on every path.
                                    item: c.item.into_row(),
                                    rank: c.rank.map(|r| WireRank::from_rank(&r, false)),
                                })
                                .collect(),
                            removed: u.removed,
                            order: u.order,
                            partial: u.partial,
                        }),
                        Event::Failed(message) => {
                            writer.send(&Response::Error {
                                id: None,
                                generation: None,
                                watch: Some(watch),
                                message,
                            });
                            false
                        }
                    }
                }
            };
            let sent = match shared.hub.watch(target, interval, sender) {
                Ok(handle) => {
                    let interval_ms = handle.interval().as_millis() as u64;
                    state.watches.insert(watch, handle);
                    if state.beat.is_none() {
                        state.beat = Some(Beat::start(writer));
                    }
                    writer.send(&Response::Watching {
                        id,
                        watch,
                        interval_ms,
                    })
                }
                Err(message) => refuse(message),
            };
            drop(held);
            sent
        }
        Request::Unwatch { id, watch } => {
            let found = state.watches.remove(&watch).is_some();
            if state.watches.is_empty() {
                state.beat = None;
            }
            writer.send(&Response::ActResult {
                id,
                ok: found,
                error: (!found).then(|| format!("no watch {watch} on this connection")),
                browse: None,
            })
        }
        Request::Shutdown { id } => {
            shared.actions.close();
            writer.send(&Response::ActResult {
                id,
                ok: true,
                error: None,
                browse: None,
            });
            shared.shutdown.store(true, Ordering::SeqCst);
            // Wake the accept loop so it sees the flag.
            let _ = UnixStream::connect(&shared.socket_path);
            false
        }
    }
}

/// What one query asks for.
struct QueryTarget<'a> {
    text: &'a str,
    domain: Option<&'a str>,
    scope: Option<&'a str>,
    relation: Option<&'a str>,
    explain: bool,
    order: crate::rank::Order,
    /// Do not expand a prefix in `text`.
    literal: bool,
}

/// The daemon's version, as `doctor` shows it. Clients and the daemon are the
/// same build only if this string (the workspace version) and the executable's
/// modification time both match, so a build that still says `0.0.0` is not
/// tied to any release and is called out.
fn version_check(version: &str, build: &str) -> Check {
    if version == "0.0.0" {
        Check {
            name: "version".into(),
            state: crate::protocol::CheckState::Degraded,
            detail: format!("0.0.0 (build {build}): this build is not tied to a release (the workspace version was never bumped)"),
            cost: Some("a reinstall of the same code is still noticed (by executable time), but the version tells you nothing".into()),
        }
    } else {
        let dev = if version.contains("-dev") {
            ", a development build, not a release"
        } else {
            ""
        };
        Check::ok("version", format!("{version} (build {build}){dev}"))
    }
}

/// How often a running query says it is still alive when it has nothing to
/// send. A client that hears nothing for much longer than this knows the
/// daemon is stuck, so it can fail with a clear message instead of waiting.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(2);

/// The heartbeat thread of one query: every `interval` it calls `beat` (which
/// sends the heartbeat), until `finished` is true or the query is cancelled. A
/// `beat` that fails means the client is not taking messages: the query is
/// cancelled, and the thread ends at once.
///
/// It looks before it waits, so a query that finished (or was cancelled) before
/// this thread first ran does not leave it asleep for a whole interval, which
/// the enclosing scope would then wait for.
fn heartbeat(
    finished: &Mutex<bool>,
    wake: &std::sync::Condvar,
    cancel: &Cancel,
    interval: std::time::Duration,
    mut beat: impl FnMut() -> bool,
) {
    let mut done = finished.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if *done || cancel.is_cancelled() {
            return;
        }
        let (guard, timeout) = wake
            .wait_timeout(done, interval)
            .unwrap_or_else(|e| e.into_inner());
        done = guard;
        if *done || cancel.is_cancelled() {
            return;
        }
        // Sent with the lock held, so the closing message cannot overtake it.
        if timeout.timed_out() && !beat() {
            cancel.cancel();
        }
    }
}

/// Run one query generation. Once `cancel` is set nothing more is sent for
/// it. There is a tiny window between the check and the write, so clients
/// must still drop results whose `gen` is older than their latest.
///
/// While the query runs, an empty, not-done `results` message goes out every
/// [`HEARTBEAT`], so silence means a stuck daemon, not a slow query.
fn run_query(
    shared: &Shared,
    writer: &Writer,
    generation: u64,
    target: &QueryTarget,
    cancel: &Cancel,
) {
    // `true` once the final message is on its way: no heartbeat may follow it.
    let finished = Mutex::new(false);
    let wake = std::sync::Condvar::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            heartbeat(&finished, &wake, cancel, HEARTBEAT, || {
                writer.send(&Response::Results {
                    generation,
                    items: None,
                    ranks: Vec::new(),
                    partial: false,
                    done: false,
                    parent: None,
                    scope: None,
                })
            })
        });
        let ranked = target.order == crate::rank::Order::Ranked;
        let outcome = shared.engine().query_relation(
            target.text,
            target.domain,
            target.scope,
            target.relation,
            target.order,
            !target.literal,
            cancel,
            &|snapshot| {
                if !cancel.is_cancelled()
                    && !writer.send(&Response::Results {
                        generation,
                        items: Some(snapshot.items.into_iter().map(Item::into_row).collect()),
                        // Ranks only when ranking was asked for.
                        ranks: if ranked {
                            snapshot
                                .ranks
                                .iter()
                                .map(|r| WireRank::from_rank(r, target.explain))
                                .collect()
                        } else {
                            Vec::new()
                        },
                        partial: false,
                        done: false,
                        parent: None,
                        scope: None,
                    })
                {
                    // The client is not taking messages: stop working for it.
                    cancel.cancel();
                }
            },
        );
        // Take the lock so a heartbeat in flight finishes first, then close.
        *finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if !cancel.is_cancelled() {
            if let Some(message) = outcome.error {
                writer.send(&error(None, Some(generation), message));
            } else {
                writer.send(&Response::Results {
                    generation,
                    items: None,
                    ranks: Vec::new(),
                    partial: outcome.partial,
                    done: true,
                    parent: outcome.parent,
                    scope: outcome.scope,
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// How long the heartbeat thread takes to exit, started after the query
    /// is already over (or cancelled), with a long interval: what a fast query
    /// does when the thread is slow to start.
    fn exit_time(finished: bool, cancelled: bool) -> Duration {
        let done = Mutex::new(finished);
        let wake = std::sync::Condvar::new();
        let cancel = Cancel::new();
        if cancelled {
            cancel.cancel();
        }
        // Notified before anybody waits: the wake-up has nobody to reach.
        wake.notify_all();
        std::thread::scope(|scope| {
            std::thread::sleep(Duration::from_millis(30));
            let started = Instant::now();
            let worker =
                scope.spawn(|| heartbeat(&done, &wake, &cancel, Duration::from_secs(3), || true));
            worker.join().unwrap();
            started.elapsed()
        })
    }

    #[test]
    fn a_heartbeat_thread_that_starts_after_the_query_ended_exits_at_once() {
        assert!(exit_time(true, false) < Duration::from_millis(500));
        assert!(exit_time(false, true) < Duration::from_millis(500));
    }

    #[test]
    fn a_heartbeat_is_sent_each_interval_until_the_query_is_done() {
        let done = Mutex::new(false);
        let wake = std::sync::Condvar::new();
        let cancel = Cancel::new();
        let beats = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                heartbeat(&done, &wake, &cancel, Duration::from_millis(20), || {
                    beats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    true
                })
            });
            while beats.load(std::sync::atomic::Ordering::SeqCst) < 3 {
                std::thread::sleep(Duration::from_millis(5));
            }
            let stopped = Instant::now();
            *done.lock().unwrap() = true;
            wake.notify_all();
            worker.join().unwrap();
            assert!(stopped.elapsed() < Duration::from_millis(500));
        });
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn a_heartbeat_the_client_does_not_take_cancels_the_query_and_ends_the_thread() {
        let done = Mutex::new(false);
        let wake = std::sync::Condvar::new();
        let cancel = Cancel::new();
        let started = Instant::now();
        // An interval of 3 s: ending right after the failed beat, not one
        // interval later, is the point.
        std::thread::scope(|scope| {
            scope
                .spawn(|| heartbeat(&done, &wake, &cancel, Duration::from_millis(20), || false))
                .join()
                .unwrap();
        });
        assert!(cancel.is_cancelled());
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
