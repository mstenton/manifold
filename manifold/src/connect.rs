//! Connect to the daemon, starting it (or replacing a stale one) if needed.
//!
//! 1. Try the socket. If a daemon answers and its hello matches ours
//!    (version, protocol, build), we are done.
//! 2. If it differs, or the handshake fails in *any* way (an error reply, a
//!    hello in an older format, no answer), it is a stale daemon: tell it to
//!    exit and wait for it to go; if it will not, kill it by the pid that
//!    holds the socket. The handshake is never what stops an upgrade.
//! 3. If nothing is listening, start `manifold daemon` detached and wait
//!    for it to come up.

use crate::{identity, paths};
use manifold_core::Client;
use manifold_core::protocol::PROTOCOL;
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

enum Probe {
    /// A daemon running this same build.
    Matches(Client),
    /// A different build was asked to exit.
    Replaced,
    NotRunning,
}

pub fn connect() -> Result<Client, String> {
    let socket = paths::socket_path()?;
    match probe(&socket)? {
        Probe::Matches(client) => return Ok(client),
        Probe::Replaced => remove_stale(&socket)?,
        Probe::NotRunning => {}
    }
    start_daemon()?;
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        match probe(&socket)? {
            Probe::Matches(client) => return Ok(client),
            Probe::Replaced => return Err("the new daemon also differs from this client".into()),
            Probe::NotRunning => std::thread::sleep(POLL),
        }
    }
    Err("the daemon did not start in time. Run `manifold daemon` in a terminal to see why.".into())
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
    // Ask it to go, on this connection or (an old daemon may have dropped it)
    // a fresh one; `remove_stale` makes sure if it will not.
    let _ = client.set_silence(Duration::from_secs(1));
    let _ = client.shutdown();
    Ok(Probe::Replaced)
}

/// Wait for the stale daemon to leave; if it does not, SIGTERM and then
/// SIGKILL the process that holds the socket, and clear the dead socket.
fn remove_stale(socket: &Path) -> Result<(), String> {
    let pid = socket_owner(socket);
    if gone(socket, LEAVE) {
        return Ok(());
    }
    if let Some(pid) = pid {
        // SAFETY: signals the process on the other end of our own socket,
        // which is the old daemon being replaced.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if gone(socket, LEAVE) {
            return Ok(());
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
        if gone(socket, LEAVE) || !Path::new(&format!("/proc/{pid}")).exists() {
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

/// The pid of the process listening on `socket`, from the kernel's record of
/// who is on the other end of a connection to it.
fn socket_owner(socket: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for SO_PEERCRED's output.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 1).then_some(cred.pid)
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
