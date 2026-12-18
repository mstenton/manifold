//! The daemon's server: accepts clients on a Unix socket and answers them.
//!
//! One thread reads each connection. Queries and actions run on their own
//! threads so a slow one never blocks the next request from that client.
//! Everything a client does is held in that connection's `ClientState`;
//! the only things shared between clients are the read-only [`Engine`] and
//! counters.

use crate::engine::Engine;
use crate::plugin::{Cancel, Outcome, Registry};
use crate::protocol::{Check, Hello, PROTOCOL, Request, Response, StatusInfo};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const SOCKET_NAME: &str = "manifold.sock";

/// Identity of this daemon, filled in by the binary.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    pub version: String,
    pub exe_mtime: u64,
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

struct Shared {
    engine: Engine,
    info: ServerInfo,
    socket_path: PathBuf,
    started: Instant,
    clients: AtomicUsize,
    shutdown: AtomicBool,
}

/// Serve until a client sends `shutdown`. Removes the socket on the way out.
pub fn serve(registry: Registry, info: ServerInfo, listener: UnixListener) -> io::Result<()> {
    let socket_path = listener
        .local_addr()?
        .as_pathname()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("listener has no path"))?;
    let shared = Arc::new(Shared {
        engine: Engine::new(registry),
        info,
        socket_path: socket_path.clone(),
        started: Instant::now(),
        clients: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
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
    Ok(())
}

/// Shared handle for writing one reply line at a time to a client.
#[derive(Clone)]
struct Writer(Arc<Mutex<UnixStream>>);

impl Writer {
    fn send(&self, response: &Response) -> bool {
        let mut line = serde_json::to_vec(response).expect("responses always serialise");
        line.push(b'\n');
        let mut stream = self.0.lock().unwrap_or_else(|e| e.into_inner());
        stream.write_all(&line).is_ok()
    }
}

/// Everything one client owns. Nothing here is visible to another client.
struct ClientState {
    greeted: bool,
    latest_gen: u64,
    current: Option<Cancel>,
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
    let writer = Writer(Arc::new(Mutex::new(write_half)));
    let _count = ClientCount::new(&shared.clients);
    let mut state = ClientState {
        greeted: false,
        latest_gen: 0,
        current: None,
    };

    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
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
}

fn error(id: Option<u64>, generation: Option<u64>, message: String) -> Response {
    Response::Error {
        id,
        generation,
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
                exe_mtime: shared.info.exe_mtime,
                pid: Some(std::process::id()),
            }))
        }
        Request::Query {
            generation,
            text,
            domain,
            scope,
        } => {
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
                };
                run_query(&shared, &writer, generation, &target, &cancel);
            });
            true
        }
        Request::Act { id, item, action } => {
            let (shared, writer) = (Arc::clone(shared), writer.clone());
            std::thread::spawn(move || {
                let result = shared.engine.act(&item, action.as_deref());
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
                components: shared.engine.components(),
            },
        }),
        Request::Doctor { id } => {
            let mut checks = vec![Check::ok(
                "socket",
                shared.socket_path.display().to_string(),
            )];
            checks.extend(shared.engine.doctor());
            writer.send(&Response::Doctor { id, checks })
        }
        Request::Shutdown { id } => {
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
}

/// Run one query generation. Once `cancel` is set nothing more is sent for
/// it. There is a tiny window between the check and the write, so clients
/// must still drop results whose `gen` is older than their latest.
fn run_query(
    shared: &Shared,
    writer: &Writer,
    generation: u64,
    target: &QueryTarget,
    cancel: &Cancel,
) {
    let outcome = shared.engine.query(
        target.text,
        target.domain,
        target.scope,
        cancel,
        &mut |items| {
            if !cancel.is_cancelled() {
                writer.send(&Response::Results {
                    generation,
                    items,
                    partial: false,
                    done: false,
                    parent: None,
                });
            }
        },
    );
    if !cancel.is_cancelled() {
        writer.send(&Response::Results {
            generation,
            items: Vec::new(),
            partial: outcome.partial,
            done: true,
            parent: outcome.parent,
        });
    }
}
