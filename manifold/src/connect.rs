//! Connect to the daemon, starting it (or replacing a stale one) if needed.
//!
//! 1. Try the socket. If a daemon answers and its hello matches ours
//!    (version, protocol, executable mtime), we are done.
//! 2. If it differs, tell it to exit and wait for it to go.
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
        Probe::Replaced => wait_until_gone(&socket)?,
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
    let hello = client
        .hello(identity::VERSION, identity::exe_mtime())
        .map_err(|e| format!("daemon handshake failed: {e}"))?;
    if hello.version == identity::VERSION
        && hello.protocol == PROTOCOL
        && hello.exe_mtime == identity::exe_mtime()
    {
        return Ok(Probe::Matches(client));
    }
    let _ = client.shutdown();
    Ok(Probe::Replaced)
}

fn wait_until_gone(socket: &Path) -> Result<(), String> {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if Client::connect(socket).is_err() {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
    Err("the old daemon did not exit".into())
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
