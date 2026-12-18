//! Drives the real `manifold` binary against a private runtime directory:
//! auto-start, reuse, replacing a stale daemon after a reinstall, and the
//! plain-language failure when there is nowhere to put the socket.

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
    /// Never leave a daemon behind.
    fn drop(&mut self) {
        if let Ok(mut c) = Client::connect(&self.socket())
            && c.hello("cleanup", "test").is_ok()
        {
            let _ = c.shutdown();
        }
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
