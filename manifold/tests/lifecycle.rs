//! Drives the real `manifold` binary against a private runtime directory:
//! auto-start, reuse, replacing a stale daemon after a reinstall, and the
//! plain-language failure when there is nowhere to put the socket.

mod common;

use manifold_core::Client;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Sandbox {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("manifold/manifold.sock")
    }

    fn run(&self, exe: &Path, args: &[&str]) -> Output {
        // A binary copied a moment ago can be "text file busy" while another
        // test's fork still holds its write handle: try again briefly.
        for attempt in 0.. {
            let result = Command::new(exe)
                .args(args)
                .env("XDG_RUNTIME_DIR", self.dir.path())
                // Never read or write the real home: everything is private.
                .env("XDG_DATA_HOME", self.dir.path().join("data-home"))
                .env("XDG_DATA_DIRS", self.dir.path().join("data"))
                .env("XDG_STATE_HOME", self.dir.path().join("state"))
                .env("HOME", self.dir.path().join("home"))
                .output();
            match result {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 50 => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => return other.unwrap(),
            }
        }
        unreachable!()
    }

    fn pid(&self, exe: &Path) -> u32 {
        let out = self.run(exe, &["status", "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["pid"].as_u64().unwrap() as u32
    }
}

impl Drop for Sandbox {
    /// Never leave a daemon (or anything it started) behind.
    fn drop(&mut self) {
        common::reap(self.dir.path());
    }
}

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_manifold"))
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn first_client_call_starts_the_daemon_and_later_calls_reuse_it() {
    let sb = Sandbox::new();
    assert!(!sb.socket().exists());
    let first = sb.pid(&exe());
    let mode = std::fs::metadata(sb.socket()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(sb.pid(&exe()), first, "second call started another daemon");

    let out = sb.run(&exe(), &["doctor"]);
    let text = String::from_utf8_lossy(&out.stdout);
    // The daemon registers the freedesktop plugin; with no entries in the
    // private data dirs it says so, and says what that costs.
    assert!(text.contains("socket:"), "{text}");
    assert!(text.contains("no apps to list"), "{text}");
}

#[test]
fn a_reinstalled_binary_replaces_the_old_daemon() {
    let sb = Sandbox::new();
    let installed = sb.dir.path().join("installed-manifold");
    std::fs::copy(exe(), &installed).unwrap();
    let old = sb.pid(&installed);

    // Reinstall different code with the *same version*: a fresh file renamed
    // over the old one (as `cargo install` does). Trailing bytes change the
    // build id and nothing else; the binary still runs.
    let fresh = sb.dir.path().join("fresh");
    std::fs::copy(exe(), &fresh).unwrap();
    append(&fresh, b"a different build");
    std::fs::rename(&fresh, &installed).unwrap();

    let new = sb.pid(&installed);
    assert_ne!(old, new, "stale daemon kept answering");
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(old) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!alive(old), "old daemon did not exit");
}

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn reinstalling_identical_code_keeps_the_daemon_and_the_status_shows_the_build() {
    let sb = Sandbox::new();
    let installed = sb.dir.path().join("installed-manifold");
    std::fs::copy(exe(), &installed).unwrap();
    let old = sb.pid(&installed);

    // A new file (new modification time) with the same contents is the same
    // build: nothing is stale, so the daemon keeps running.
    let fresh = sb.dir.path().join("fresh");
    std::fs::copy(exe(), &fresh).unwrap();
    std::fs::rename(&fresh, &installed).unwrap();
    assert_eq!(sb.pid(&installed), old);

    // doctor names the version and the build, so a dev build is visible.
    let doctor = String::from_utf8_lossy(&sb.run(&installed, &["doctor"]).stdout).to_string();
    assert!(doctor.contains(env!("CARGO_PKG_VERSION")), "{doctor}");
    assert!(doctor.contains("build "), "{doctor}");
}

#[test]
fn two_builds_with_the_same_version_but_different_code_replace_each_other() {
    let sb = Sandbox::new();
    let (one, two) = (
        sb.dir.path().join("manifold-one"),
        sb.dir.path().join("manifold-two"),
    );
    std::fs::copy(exe(), &one).unwrap();
    std::fs::copy(exe(), &two).unwrap();
    append(&two, b"patched");
    let first = sb.pid(&one);
    let second = sb.pid(&two);
    assert_ne!(first, second, "a different build must not reuse the daemon");
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(first) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!alive(first));
}

#[test]
fn without_a_runtime_dir_the_error_says_what_to_do() {
    let out = Command::new(exe())
        .arg("status")
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("XDG_RUNTIME_DIR"), "{err}");
}

// ---- a daemon from an older version that cannot be talked to

/// Not a test: when `MANIFOLD_FAKE_DAEMON=<mode>:<socket>` is set, the test
/// binary runs this as a stand-in for an old daemon (a separate process, so
/// the client can kill it). Modes: `error` (answers the hello with the error
/// an old daemon gave, exits when asked to shut down), `stubborn` (the same,
/// but ignores shutdown and SIGTERM), `garbage` (answers with text that is
/// not JSON), `oldhello` (a well-formed hello in the old format).
#[test]
fn fake_old_daemon() {
    use std::io::{BufRead, BufReader, Write};
    let Ok(spec) = std::env::var("MANIFOLD_FAKE_DAEMON") else {
        return;
    };
    let (mode, socket) = spec.split_once(':').unwrap();
    let (mode, socket) = (mode.to_string(), PathBuf::from(socket));
    if mode == "stubborn" {
        // SAFETY: ignoring a signal has no preconditions.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    for stream in listener.incoming().flatten() {
        let mode = mode.clone();
        std::thread::spawn(move || {
            let mut out = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if line.contains("\"shutdown\"") {
                    if mode == "stubborn" {
                        continue;
                    }
                    let _ = writeln!(out, r#"{{"type":"ok","id":2}}"#);
                    std::process::exit(0);
                }
                let reply = match mode.as_str() {
                    "garbage" => "this is not json".to_string(),
                    "oldhello" => {
                        r#"{"type":"hello","version":"0.1.0","protocol":"1","exe_mtime":5}"#.into()
                    }
                    _ => r#"{"type":"error","message":"bad request: missing field `exe_mtime`"}"#
                        .into(),
                };
                let _ = writeln!(out, "{reply}");
            }
        });
    }
}

/// Start the stand-in old daemon on `sb`'s socket and wait until it listens.
fn start_fake(sb: &Sandbox, mode: &str) -> std::process::Child {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fake_old_daemon",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "MANIFOLD_FAKE_DAEMON",
            format!("{mode}:{}", sb.socket().display()),
        )
        // Names the sandbox, so the guard in `Sandbox` finds and kills it.
        .env("XDG_RUNTIME_DIR", sb.dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Client::connect(&sb.socket()).is_err() {
        assert!(Instant::now() < deadline, "the fake daemon did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    child
}

fn replaces_an_old_daemon(mode: &str) {
    let sb = Sandbox::new();
    let mut old = start_fake(&sb, mode);
    let old_pid = old.id();
    let new_pid = sb.pid(&exe());
    assert_ne!(
        old_pid, new_pid,
        "{mode}: the old daemon must not be reused"
    );
    // The old process is gone (reaped by wait, so not merely a zombie).
    let deadline = Instant::now() + Duration::from_secs(5);
    while old.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "{mode}: the old daemon is still running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(alive(new_pid), "{mode}: the new daemon is running");
}

#[test]
fn an_old_daemon_that_errors_on_the_hello_is_asked_to_leave_and_replaced() {
    replaces_an_old_daemon("error");
}

#[test]
fn an_old_daemon_whose_hello_is_not_json_is_replaced() {
    replaces_an_old_daemon("garbage");
}

#[test]
fn an_old_format_hello_is_replaced() {
    replaces_an_old_daemon("oldhello");
}

#[test]
fn an_old_daemon_that_ignores_shutdown_and_sigterm_is_killed_by_its_socket() {
    replaces_an_old_daemon("stubborn");
}

/// Daemons (not the stand-in) still running for this sandbox.
fn daemons(sb: &Sandbox) -> Vec<i32> {
    common::leftovers(sb.dir.path())
        .into_iter()
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains("\0daemon"))
        })
        .collect()
}

/// `clients` clients start at the same moment against one stale daemon: every
/// one is answered, by the same new daemon, and only one new daemon is left.
fn clients_race_for_a_stale_daemon(mode: &str, clients: usize) {
    let sb = Sandbox::new();
    let mut old = start_fake(&sb, mode);
    let answers: Vec<u32> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..clients)
            .map(|_| scope.spawn(|| sb.pid(&exe())))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(
        answers.windows(2).all(|w| w[0] == w[1]),
        "{mode}: the clients were answered by different daemons: {answers:?}"
    );
    assert_ne!(answers[0], old.id(), "{mode}: the old daemon answered");
    assert!(alive(answers[0]), "{mode}: the new daemon was killed");
    assert_eq!(
        daemons(&sb),
        [answers[0] as i32],
        "{mode}: exactly one new daemon should be left"
    );
    // And it keeps answering: nobody killed it after the fact.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sb.pid(&exe()), answers[0]);
    let _ = old.wait();
}

#[test]
fn four_clients_at_once_against_a_stale_daemon_get_one_new_daemon_and_all_answers() {
    for _ in 0..3 {
        clients_race_for_a_stale_daemon("error", 4);
    }
}

#[test]
fn the_same_when_the_stale_daemon_ignores_shutdown_and_sigterm() {
    clients_race_for_a_stale_daemon("stubborn", 4);
}

#[test]
fn two_clients_when_nothing_is_running_start_one_daemon() {
    let sb = Sandbox::new();
    let pids: Vec<u32> = std::thread::scope(|scope| {
        let a = scope.spawn(|| sb.pid(&exe()));
        let b = scope.spawn(|| sb.pid(&exe()));
        vec![a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(pids[0], pids[1]);
    assert_eq!(daemons(&sb), [pids[0] as i32]);
}

#[test]
fn a_restart_while_a_show_run_ignores_sigterm_still_gets_a_daemon() {
    // The 0.4.0 restart race. `shutdown` returns once the socket is gone, but
    // the old daemon keeps `daemon.lock` while it stops the run (a SIGTERM
    // grace, then SIGKILL). A client arriving then used to start a daemon
    // that gave up on the lock and exited silently, and failed after 3 s.
    let sb = Sandbox::new();
    let exe = exe();
    let old = sb.pid(&exe);
    let act = sb.run(&exe, &["act", "command:trap \"\" TERM; sleep 60", "show"]);
    assert!(
        act.status.success(),
        "{}",
        String::from_utf8_lossy(&act.stderr)
    );
    let down = sb.run(&exe, &["shutdown"]);
    assert!(
        down.status.success(),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );
    let started = Instant::now();
    let status = sb.run(&exe, &["status", "--json"]);
    assert!(
        status.status.success(),
        "status failed after {:?}: {}",
        started.elapsed(),
        String::from_utf8_lossy(&status.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let new = v["pid"].as_u64().unwrap() as u32;
    assert_ne!(new, old, "a new daemon answered");
    assert!(!alive(old), "the old daemon is gone");
    // The wait said what it was waiting for, since it took longer than a second.
    let said = String::from_utf8_lossy(&status.stderr);
    if started.elapsed() > Duration::from_secs(2) {
        assert!(said.contains("waiting for the previous daemon"), "{said}");
    }
}
