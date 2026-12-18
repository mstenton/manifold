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
        Command::new(exe)
            .args(args)
            .env("XDG_RUNTIME_DIR", self.dir.path())
            // Never read or write the real home: everything is private.
            .env("XDG_DATA_HOME", self.dir.path().join("data-home"))
            .env("XDG_DATA_DIRS", self.dir.path().join("data"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("HOME", self.dir.path().join("home"))
            .output()
            .unwrap()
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
            && c.hello("cleanup", 0).is_ok()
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

    // Reinstall: a fresh file renamed over the old one (as `cargo install` does).
    let fresh = sb.dir.path().join("fresh");
    std::fs::copy(exe(), &fresh).unwrap();
    std::fs::rename(&fresh, &installed).unwrap();

    let new = sb.pid(&installed);
    assert_ne!(old, new, "stale daemon kept answering");
    let deadline = Instant::now() + Duration::from_secs(3);
    while alive(old) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!alive(old), "old daemon did not exit");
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
