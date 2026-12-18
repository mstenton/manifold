//! The whole apps slice through the real binary: a fake desktop environment
//! (private XDG directories), a real daemon, the real CLI.

mod common;

use manifold_core::Client;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Desktop {
    dir: tempfile::TempDir,
}

impl Desktop {
    fn new() -> Self {
        let d = Desktop {
            dir: tempfile::tempdir().unwrap(),
        };
        for sub in ["data/applications", "run", "state", "home"] {
            std::fs::create_dir_all(d.p(sub)).unwrap();
        }
        d
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn app(&self, id: &str, name: &str, exec: &str) {
        std::fs::write(
            self.p("data/applications").join(id),
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n"),
        )
        .unwrap();
    }

    fn manifold(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_manifold"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("XDG_CURRENT_DESKTOP", "Test")
            .env("HOME", self.p("home"))
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.manifold(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn stop_daemon(&self) {
        let socket = self.p("run/manifold/manifold.sock");
        if let Ok(mut c) = Client::connect(&socket)
            && c.hello("test", "test").is_ok()
        {
            let _ = c.shutdown();
            let deadline = Instant::now() + Duration::from_secs(3);
            while socket.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.stop_daemon();
        // And kill whatever the test left running.
        common::reap(&self.p("run"));
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn list_and_search_show_apps_with_their_actions() {
    let d = Desktop::new();
    d.app("alpha.desktop", "Alpha Editor", "true");
    d.app("beta.desktop", "Beta Browser", "true");

    let listed = d.json(&["list", "apps", "--json"]);
    assert_eq!(ids(&listed), ["alpha.desktop", "beta.desktop"]);
    assert_eq!(listed["partial"], false);
    let first = &listed["items"][0];
    assert_eq!(first["domain"], "apps");
    assert_eq!(first["type"], "app");
    assert_eq!(first["actions"][0]["id"], "launch");

    assert_eq!(
        ids(&d.json(&["search", "brow", "--json"])),
        ["beta.desktop"]
    );
    assert!(ids(&d.json(&["search", "zzzz", "--json"])).is_empty());
    assert!(ids(&d.json(&["list", "nothing", "--json"])).is_empty());

    let plain = String::from_utf8(d.manifold(&["list", "apps"]).stdout).unwrap();
    assert!(
        plain.contains("Alpha Editor") && plain.contains("alpha.desktop"),
        "{plain}"
    );
    assert!(plain.contains("launch"), "{plain}");
}

#[test]
fn act_launches_detached_and_remembers_what_you_use_across_restarts() {
    let d = Desktop::new();
    let marker = d.p("launched");
    d.app("alpha.desktop", "Alpha", "true");
    d.app(
        "beta.desktop",
        "Beta",
        &format!("touch {}", marker.display()),
    );
    assert_eq!(
        ids(&d.json(&["list", "apps", "--order", "ranked", "--json"])),
        ["alpha.desktop", "beta.desktop"]
    );

    let out = d.manifold(&["act", "beta.desktop"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_for("the app to run", || marker.exists());
    assert!(d.p("state/manifold/usage.json").exists());

    // A new daemon reads the saved counts: Beta now comes first.
    d.stop_daemon();
    assert_eq!(
        ids(&d.json(&["list", "apps", "--order", "ranked", "--json"])),
        ["beta.desktop", "alpha.desktop"]
    );
}

#[test]
fn act_errors_are_plain_and_json_stays_valid() {
    let d = Desktop::new();
    d.app("alpha.desktop", "Alpha", "true");

    let out = d.manifold(&["act", "ghost.desktop"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no such item: ghost.desktop"));

    let out = d.manifold(&["act", "alpha.desktop", "dance", "--json"]);
    assert!(!out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("no action 'dance'"));
    assert!(out.stderr.is_empty());

    let out = d.manifold(&["act", "alpha.desktop", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
}

#[test]
fn newly_installed_apps_appear_without_restarting_the_daemon() {
    let d = Desktop::new();
    d.app("alpha.desktop", "Alpha", "true");
    assert_eq!(ids(&d.json(&["list", "apps", "--json"])), ["alpha.desktop"]);
    let pid = d.json(&["status", "--json"])["pid"].clone();

    d.app("gamma.desktop", "Gamma", "true");
    wait_for("gamma to appear", || {
        ids(&d.json(&["list", "apps", "--json"])).contains(&"gamma.desktop".to_string())
    });
    assert_eq!(
        d.json(&["status", "--json"])["pid"],
        pid,
        "the daemon restarted"
    );
}

#[test]
fn doctor_says_what_apps_need() {
    let d = Desktop::new();
    d.app("alpha.desktop", "Alpha", "true");
    let out = d.manifold(&["doctor"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("desktop entries: 1 apps from 1 directory"),
        "{text}"
    );
    assert!(text.contains("app watcher"), "{text}");
    assert!(text.contains("terminal"), "{text}");
    assert!(text.contains("usage"), "{text}");
    assert!(!text.contains("no domains loaded"), "{text}");
}
