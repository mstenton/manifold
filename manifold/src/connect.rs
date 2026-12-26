//! Connect to the daemon, starting it (or replacing a stale one) if needed.
//!
//! 1. Try the socket. If a daemon answers and its hello matches ours
//!    (version, protocol, build), we are done.
//! 2. If it differs, or the handshake fails in *any* way (an error reply, a
//!    hello in an older format, no answer), it is a stale daemon. One client
//!    at a time (a lock beside the socket) asks it to exit and waits; if it
//!    will not go, it is killed by the pid at the other end of the connection
//!    that failed the handshake, and only while it still owns the socket. The
//!    handshake is never what stops an upgrade.
//! 3. If nothing is listening, start `manifold daemon` detached and wait
//!    for it to come up.

use crate::{daemon, identity, paths};
use manifold_core::Client;
use manifold_core::protocol::PROTOCOL;
use manifold_core::signal;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(25);
/// A hello is answered at once; a daemon that is silent this long is stuck.
const HELLO_WAIT: Duration = Duration::from_secs(3);
/// How long a stale daemon gets to leave after being asked, then after SIGTERM.
const LEAVE: Duration = Duration::from_millis(1500);
/// How long a client waits for another that is replacing the daemon.
const LOCK_WAIT: Duration = Duration::from_secs(10);

pub fn connect() -> Result<Client, String> {
    let socket = paths::socket_path()?;
    // The common case: a daemon of this build answers. No lock needed.
    if let Probe::Matches(client) = probe(&socket)? {
        return Ok(client);
    }
    // Replacing or starting a daemon is done by one client at a time. The
    // lock is held until the new daemon answers, and the daemon is probed
    // again once it is ours: a client that waited finds the first one's new
    // daemon and has nothing to replace.
    let _one_at_a_time = ReplaceLock::take(&socket);
    match probe(&socket)? {
        Probe::Matches(client) => return Ok(client),
        Probe::Stale { mut client, pid } => {
            // Ask it to go; its own pid (from this very connection, not a
            // later one) is only used if it will not.
            let _ = client.set_silence(Duration::from_secs(1));
            let _ = client.shutdown();
            drop(client);
            remove_stale(&socket, pid, LEAVE)?;
        }
        Probe::NotRunning => {}
    }
    // The old daemon removes its socket first and keeps its lock until its
    // actions and runs are stopped: a new one started now would only wait.
    if let Some(client) = wait_for_old_daemon(&socket)? {
        return Ok(client);
    }
    start_daemon()?;
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        match probe(&socket)? {
            Probe::Matches(client) => return Ok(client),
            Probe::Stale { .. } => {
                return Err("the new daemon also differs from this client".into());
            }
            Probe::NotRunning => std::thread::sleep(POLL),
        }
    }
    Err("the daemon did not start in time. Run `manifold daemon` in a terminal to see why.".into())
}

/// Wait for a daemon that is shutting down to let go of `daemon.lock`
/// (up to [`daemon::HANDOVER`], the longest a shutdown takes). Returns a
/// client if a daemon of this build turned up meanwhile (one that was still
/// starting), `None` when the lock is free and a new daemon can be started.
/// After a second it says on stderr what it is waiting for.
fn wait_for_old_daemon(socket: &Path) -> Result<Option<Client>, String> {
    let lock_path = paths::lock_path()?;
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    else {
        return Ok(None); // nothing to wait on; starting will say what is wrong
    };
    let started = Instant::now();
    let mut said = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(None), // dropped with `file`: the lock is not kept
            Err(std::fs::TryLockError::Error(_)) => return Ok(None),
            Err(std::fs::TryLockError::WouldBlock) => {}
        }
        // A daemon that is merely starting holds the lock for good: it counts
        // as soon as it answers.
        if let Probe::Matches(client) = probe(socket)? {
            return Ok(Some(client));
        }
        let holder = daemon::lock_holder(&lock_path);
        if started.elapsed() >= daemon::HANDOVER {
            return Err(format!(
                "the previous daemon{} is still shutting down after {} s. Try again in a moment.",
                holder.map(|p| format!(" (pid {p})")).unwrap_or_default(),
                daemon::HANDOVER.as_secs()
            ));
        }
        if !said && started.elapsed() >= Duration::from_secs(1) {
            said = true;
            eprintln!(
                "waiting for the previous daemon{} to finish stopping its actions and runs…",
                holder.map(|p| format!(" (pid {p})")).unwrap_or_default()
            );
        }
        std::thread::sleep(POLL);
    }
}

/// Held while a client replaces or starts the daemon (`connect.lock` beside
/// the socket; released when the client exits, however it exits).
struct ReplaceLock(#[allow(dead_code)] Option<std::fs::File>);

impl ReplaceLock {
    /// Wait up to [`LOCK_WAIT`] for it. If another client holds it for longer
    /// than that, carry on without: the handshake must never stop an upgrade.
    fn take(socket: &Path) -> Self {
        use std::os::fd::AsRawFd;
        let Some(dir) = socket.parent() else {
            return ReplaceLock(None);
        };
        let file = manifold_core::server::prepare_dir(dir).ok().and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("connect.lock"))
                .ok()
        });
        let Some(file) = file else {
            return ReplaceLock(None);
        };
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            // SAFETY: flock on a descriptor we own.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return ReplaceLock(Some(file));
            }
            if Instant::now() >= deadline {
                return ReplaceLock(None);
            }
            std::thread::sleep(POLL);
        }
    }
}

enum Probe {
    /// A daemon running this same build.
    Matches(Client),
    /// A daemon that is not: a different build, or one we cannot talk to.
    /// `pid` is the process at the other end of *this* connection.
    Stale {
        client: Client,
        pid: Option<i32>,
    },
    NotRunning,
}

/// `manifold shutdown`: ask the daemon to exit and wait for it to go. Never
/// starts one: with none running there is nothing to do, and that is success.
pub fn stop_daemon() -> Result<(), String> {
    let socket = paths::socket_path()?;
    let mut client = match probe(&socket)? {
        Probe::NotRunning => return Ok(()),
        Probe::Matches(client) | Probe::Stale { client, .. } => client,
    };
    let _ = client.set_silence(Duration::from_secs(1));
    let _ = client.shutdown();
    drop(client);
    if gone(&socket, LEAVE) {
        Ok(())
    } else {
        Err("the daemon was asked to exit and has not yet".into())
    }
}

fn probe(socket: &Path) -> Result<Probe, String> {
    let mut client = match Client::connect(socket) {
        Ok(c) => c,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Probe::NotRunning);
        }
        Err(e) => return Err(format!("cannot connect to {}: {e}", socket.display())),
    };
    let pid = peer_pid(&client);
    let _ = client.set_silence(HELLO_WAIT);
    // Whatever goes wrong here (an old daemon that cannot read our hello
    // answers with an error; a stuck one says nothing) the daemon is stale.
    let current = client
        .hello(identity::VERSION, identity::build_id())
        .is_ok_and(|h| {
            h.version == identity::VERSION
                && h.protocol == PROTOCOL
                && h.build == identity::build_id()
        });
    if current {
        let _ = client.set_silence(manifold_core::client::SILENCE);
        return Ok(Probe::Matches(client));
    }
    Ok(Probe::Stale { client, pid })
}

/// Wait for the stale daemon `pid` to leave; if it does not, SIGTERM and then
/// SIGKILL it, and clear the dead socket. `pid` is the process that failed
/// the handshake. Before each signal it is checked to still be the one that
/// owns the socket: if something else owns it now (a replacement started by
/// someone else), the stale daemon is gone and nothing is signalled.
fn remove_stale(socket: &Path, pid: Option<i32>, leave: Duration) -> Result<(), String> {
    if gone(socket, leave) {
        return Ok(());
    }
    if let Some(pid) = pid {
        if !owns(socket, pid) {
            return Ok(());
        }
        // Signals the process the kernel says owns our socket and failed the
        // handshake, which is the old daemon being replaced. A refused pid
        // (1 or below) falls through to the error below.
        let _ = signal::kill_process(pid, libc::SIGTERM);
        if gone(socket, leave) || !owns(socket, pid) {
            return Ok(());
        }
        let _ = signal::kill_process(pid, libc::SIGKILL);
        if gone(socket, leave) || !signal::process_exists(pid) {
            let _ = std::fs::remove_file(socket);
            return Ok(());
        }
    }
    Err(format!(
        "the old daemon did not exit and could not be stopped{}. Stop it by hand, then try again.",
        pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
    ))
}

fn gone(socket: &Path, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        // A connection refused (or no socket file) means nobody is listening.
        if Client::connect(socket).is_err() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// Whether `pid` is the process listening on `socket` right now.
fn owns(socket: &Path, pid: i32) -> bool {
    Client::connect(socket)
        .ok()
        .is_some_and(|c| peer_pid(&c) == Some(pid))
}

/// The pid of the process at the other end of `client`'s socket, from the
/// kernel's record of the connection, never from what the peer said in `hello`.
fn peer_pid(client: &Client) -> Option<i32> {
    signal::peer_pid(client)
}

/// Start the daemon in its own session with no terminal, so closing
/// whatever launched us never kills it.
fn start_daemon() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find own executable: {e}"))?;
    let mut command = Command::new(exe);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot start the daemon: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn nothing_is_signalled_when_the_socket_belongs_to_someone_else_now() {
        // The socket is owned by this test process, as a replacement daemon
        // started by another client would be; the pid that "failed the
        // handshake" is a sleep that has nothing to do with it.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("manifold.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let mut stale = Command::new("sleep").arg("30").spawn().unwrap();
        let result = remove_stale(&socket, Some(stale.id() as i32), Duration::from_millis(50));
        assert!(result.is_ok(), "{result:?}");
        assert!(
            stale.try_wait().unwrap().is_none(),
            "the process that did not own the socket was signalled"
        );
        let _ = stale.kill();
        let _ = stale.wait();
    }

    #[test]
    fn the_pid_to_signal_is_the_kernels_not_the_one_a_stale_daemon_claims() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("m.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // A "daemon" of another version whose hello says it is pid 1.
        let liar = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let hello = r#"{"type":"hello","version":"0","protocol":"x","build":"x","pid":1}"#;
            (&stream)
                .write_all(format!("{hello}\n").as_bytes())
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let probed = probe(&socket).unwrap();
        let Probe::Stale { pid, .. } = probed else {
            panic!("a daemon of another version is stale");
        };
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(pid, Some(me), "the kernel's pid, not the claimed 1");
        liar.join().unwrap();
    }

    #[test]
    fn the_replace_lock_is_held_by_one_client_at_a_time_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("manifold/manifold.sock");
        let first = ReplaceLock::take(&socket);
        assert!(first.0.is_some());
        // A second holder cannot get it while the first has it: try without waiting.
        let second = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("manifold/connect.lock"))
            .unwrap();
        use std::os::fd::AsRawFd;
        let busy = unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_ne!(busy, 0, "the lock was not held");
        drop(first);
        // (A process forked by another test at this moment holds the file
        // until it execs; give it a moment.)
        let deadline = Instant::now() + Duration::from_secs(2);
        let free = loop {
            let r = unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if r == 0 || Instant::now() > deadline {
                break r;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(free, 0, "the lock was not released");
    }
}
