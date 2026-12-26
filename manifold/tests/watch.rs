//! `manifold watch`, as a program: what it prints, how it ends, and what it
//! does when the daemon restarts or hangs. Real daemon, private directories.

mod common;

use manifold_core::signal;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

struct World {
    dir: tempfile::TempDir,
    children: std::cell::RefCell<Vec<Child>>,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
            children: Default::default(),
        };
        for d in ["run", "state", "data/applications", "bin", "config", "home"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_manifold"));
        c.args(args)
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env_remove("ROFI_PLUGIN_PATH");
        c
    }

    fn manifold(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// `manifold watch ...` running, with its stdout read line by line.
    fn watch(&self, args: &[&str]) -> Watching {
        let mut all = vec!["watch"];
        all.extend_from_slice(args);
        let mut child = self
            .command(&all)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let pid = child.id() as i64;
        self.children.borrow_mut().push(child);
        Watching { pid, lines: rx }
    }

    /// Watches the daemon has open, asked the way a script would.
    fn watches_open(&self) -> usize {
        let out = self.manifold(&["status", "--json"]);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["watches"].as_u64().unwrap() as usize
    }

    fn wait_exit(&self, w: &Watching, secs: u64) -> std::process::ExitStatus {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            for child in self.children.borrow_mut().iter_mut() {
                if child.id() as i64 == w.pid
                    && let Some(status) = child.try_wait().unwrap()
                {
                    return status;
                }
            }
            assert!(Instant::now() < end, "the watch did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for child in self.children.borrow_mut().iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        common::reap(&self.p("run"));
    }
}

struct Watching {
    pid: i64,
    lines: Receiver<String>,
}

impl Watching {
    fn line(&self, secs: u64) -> Option<String> {
        match self.lines.recv_timeout(Duration::from_secs(secs)) {
            Ok(l) => Some(l),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    fn json(&self, secs: u64) -> Value {
        let line = self.line(secs).expect("a line");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    }

    /// Lines until one has `event` == `name`; the ones skipped are returned too.
    fn until(&self, name: &str, secs: u64) -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut seen = Vec::new();
        while Instant::now() < end {
            let Some(line) = self.line(1) else { continue };
            let v: Value = serde_json::from_str(&line).unwrap();
            let done = v["event"] == name;
            seen.push(v);
            if done {
                return seen;
            }
        }
        panic!("no {name} event; saw {seen:?}");
    }
}

#[test]
fn json_prints_one_line_per_change_naming_its_id_and_ctrl_c_ends_it_with_nothing_left() {
    let w = World::new();
    let watch = w.watch(&["--json", "metric:memory.total", "metric:nobody"]);
    let first = watch.json(10);
    assert_eq!(first["event"], "changed");
    assert_eq!(first["id"], "metric:memory.total");
    assert_eq!(first["seq"], 1);
    assert!(first["item"]["properties"]["value"].as_u64().unwrap() > 0);
    assert_eq!(first["item"]["properties"]["unit"], "bytes");
    let second = watch.json(5);
    assert_eq!(
        (second["event"].as_str(), second["id"].as_str()),
        (Some("removed"), Some("metric:nobody"))
    );
    assert_eq!(w.watches_open(), 1);
    signal::kill_process(watch.pid as i32, libc::SIGINT).unwrap();
    let status = w.wait_exit(&watch, 5);
    assert!(status.success(), "{status:?}");
    let end = Instant::now() + Duration::from_secs(3);
    while w.watches_open() != 0 {
        assert!(Instant::now() < end, "the daemon still holds the watch");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn plain_output_is_readable_and_events_about_the_connection_stay_off_stdout() {
    let w = World::new();
    let watch = w.watch(&["metric:memory.total", "metric:nobody"]);
    let first = watch.line(10).unwrap();
    assert!(
        first.starts_with("changed  metric:memory.total  Memory total  "),
        "{first}"
    );
    assert!(first.ends_with(" bytes"), "{first}");
    assert_eq!(watch.line(5).unwrap(), "removed  metric:nobody");
}

#[test]
fn a_runs_state_changing_is_reported_through_the_cli() {
    let w = World::new();
    // A run the test ends itself (not one that ends after a second, which a
    // slow start of the watch can miss): it waits for a file, then fails.
    let gate = w.p("gate");
    let line = format!(
        "command:while [ ! -f {} ]; do sleep 0.05; done; exit 3",
        gate.display()
    );
    let act = w.manifold(&["act", &line, "run"]);
    assert!(
        act.status.success(),
        "{}",
        String::from_utf8_lossy(&act.stderr)
    );
    let list = w.manifold(&["list", "commands", "--json"]);
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let run = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "invocation")
        .expect("the run")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let watch = w.watch(&["--json", "--interval", "100ms", &run]);
    let first = watch.json(10);
    assert_eq!(first["item"]["properties"]["state"], "running");
    std::fs::write(&gate, "").unwrap();
    let ended = watch.json(10);
    assert_eq!(ended["id"], run.as_str());
    assert_eq!(ended["item"]["properties"]["state"], "failed");
    assert_eq!(ended["item"]["properties"]["exit_code"], 3);
    let actions: Vec<&str> = ended["item"]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert!(!actions.contains(&"stop"), "{actions:?}");
}

#[test]
fn a_query_watch_names_the_order_and_a_list_that_changes() {
    let w = World::new();
    let watch = w.watch(&["--json", "--domain", "commands", "--interval", "100ms"]);
    let first = watch.until("order", 10);
    assert_eq!(first.last().unwrap()["ids"], serde_json::json!([]));
    let act = w.manifold(&["act", "command:sleep 5", "run"]);
    assert!(act.status.success());
    let events = watch.until("order", 10);
    let changed = events
        .iter()
        .find(|e| e["event"] == "changed")
        .expect("the new run");
    assert_eq!(changed["item"]["type"], "invocation");
    // The run, and the command it came from (remembered in the list).
    assert!(!events.last().unwrap()["ids"].as_array().unwrap().is_empty());
}

#[test]
fn a_closed_stdout_ends_the_watch_even_when_it_has_nothing_to_say() {
    let w = World::new();
    let mut child = w
        .command(&["watch", "metric:nobody"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i64;
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert_eq!(first.trim(), "removed  metric:nobody");
    w.children.borrow_mut().push(child);
    // Nothing more will ever be written: only the poll on stdout can notice
    // that the reader left.
    drop(reader);
    let status = w.wait_exit(
        &Watching {
            pid,
            lines: channel().1,
        },
        5,
    );
    assert!(status.success(), "{status:?}");
}

#[test]
fn a_daemon_that_restarts_is_reported_and_watched_again() {
    let w = World::new();
    let watch = w.watch(&["--json", "metric:memory.total"]);
    assert_eq!(watch.json(10)["event"], "changed");
    assert!(w.manifold(&["shutdown"]).status.success());
    let lost = watch.until("disconnected", 10);
    assert!(
        lost.iter().all(|e| e["event"] == "disconnected"),
        "{lost:?}"
    );
    let back = watch.until("reconnected", 20);
    assert_eq!(back.last().unwrap()["event"], "reconnected");
    let again = watch.json(10);
    assert_eq!(
        (again["event"].as_str(), again["seq"].as_u64()),
        (Some("changed"), Some(1)),
        "a new baseline"
    );
}

#[test]
fn an_item_that_went_away_while_disconnected_is_reported_removed() {
    let w = World::new();
    assert!(
        w.manifold(&["act", "command:sleep 30", "run"])
            .status
            .success()
    );
    let list: Value =
        serde_json::from_slice(&w.manifold(&["list", "commands", "--json"]).stdout).unwrap();
    let run = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "invocation")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let watch = w.watch(&["--json", &run, "metric:memory.total"]);
    watch.json(10);
    watch.json(10);
    assert!(w.manifold(&["shutdown"]).status.success());
    watch.until("reconnected", 30);
    // The new daemon has no such run, and says so.
    let events: Vec<Value> = std::iter::from_fn(|| watch.line(3))
        .map(|l| serde_json::from_str(&l).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "removed" && e["id"] == run.as_str()),
        "{events:?}"
    );
}

#[test]
fn a_daemon_that_stops_answering_without_closing_the_socket_is_lost_and_replaced() {
    let w = World::new();
    let watch = w.watch(&["--json", "--silence", "3s", "metric:memory.total"]);
    assert_eq!(watch.json(10)["event"], "changed");
    let status: Value = serde_json::from_slice(&w.manifold(&["status", "--json"]).stdout).unwrap();
    let daemon = status["pid"].as_u64().unwrap() as i32;
    assert!(daemon > 1);
    // The daemon is alive, holds the socket, and says nothing: stopped.
    signal::kill_process(daemon, libc::SIGSTOP).unwrap();
    let started = Instant::now();
    let lost = watch.until("disconnected", 15);
    assert!(
        lost.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("nothing heard"),
        "{lost:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "it waited for the silence limit"
    );
    // A new daemon replaces the hung one, and the watch goes on.
    watch.until("reconnected", 40);
    assert_eq!(watch.json(10)["event"], "changed");
}

#[test]
fn asking_for_nothing_or_for_both_is_a_clear_error() {
    let w = World::new();
    let none = w.manifold(&["watch"]);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("say what to watch"));
    let both = w.manifold(&["watch", "x", "--query", "y"]);
    assert!(!both.status.success());
    let unit = w.manifold(&["watch", "x", "--interval", "5"]);
    assert!(
        String::from_utf8_lossy(&unit.stderr).contains("unit"),
        "{}",
        String::from_utf8_lossy(&unit.stderr)
    );
    let quick = w.manifold(&["watch", "x", "--silence", "1s"]);
    assert!(String::from_utf8_lossy(&quick.stderr).contains("at least 3 s"));
}

#[test]
fn a_question_that_cannot_be_asked_ends_the_watch_with_the_reason() {
    let w = World::new();
    let plain = w.manifold(&["watch", "--scope", "nowhere"]);
    assert!(!plain.status.success());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("nowhere"));
    let json = w.manifold(&["watch", "--json", "--scope", "nowhere"]);
    assert!(!json.status.success());
    let last = String::from_utf8_lossy(&json.stdout);
    let event: Value = serde_json::from_str(last.lines().last().unwrap()).unwrap();
    assert_eq!(event["event"], "error");
    assert!(event["message"].as_str().unwrap().contains("nowhere"));
}
