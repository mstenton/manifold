//! `manifold rofi` through the real binary: a private home and daemon, with
//! this test playing rofi (events in on stdin, pages out on stdout).

mod common;

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["run", "state", "data/applications", "bin", "config"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        for f in ["home/Projects/manifold/main.rs", "home/zeta.txt"] {
            std::fs::create_dir_all(w.p(f).parent().unwrap()).unwrap();
            std::fs::write(w.p(f), "").unwrap();
        }
        // Commands run under `sh`, looked up in the client's (private) PATH.
        std::os::unix::fs::symlink("/bin/sh", w.p("bin/sh")).unwrap();
        let opener = w.p("bin/xdg-open");
        std::fs::write(
            &opener,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\n",
                w.p("opened").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_manifold"));
        c.env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", self.p("bin"));
        c
    }

    /// Start `manifold rofi` with its output read on another thread.
    fn rofi(&self) -> Rofi {
        let mut child = self
            .command()
            .arg("rofi")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, pages) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str::<Value>(&line).expect("a page is JSON"));
            }
        });
        let stdin = child.stdin.take().unwrap();
        Rofi {
            child,
            stdin,
            pages,
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Shut the daemon down, then kill whatever the test left running.
        common::reap(&self.p("run"));
    }
}

struct Rofi {
    child: Child,
    stdin: ChildStdin,
    pages: Receiver<Value>,
}

impl Rofi {
    fn send(&mut self, name: &str, value: &str, data: &str) {
        let event = json!({"name": name, "value": value, "data": data});
        writeln!(self.stdin, "{event}").unwrap();
    }

    /// Read pages until one satisfies `want`; fail after a few seconds.
    fn page_where(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.pages.recv_timeout(left) {
                Ok(page) if want(&page) => return page,
                Ok(_) => {}
                Err(_) => panic!("no page showed {what}"),
            }
        }
    }

    fn wait_exit(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        false
    }
}

fn texts(page: &Value) -> Vec<String> {
    page["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["text"].as_str().unwrap().to_string())
        .collect()
}

fn row_of(page: &Value, label: &str) -> String {
    let lines = page["lines"].as_array().unwrap();
    lines
        .iter()
        .find(|l| l["text"].as_str().unwrap().starts_with(label))
        .unwrap_or_else(|| panic!("no row {label} in {:?}", texts(page)))["data"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn searching_browsing_and_opening_through_the_rofi_protocol() {
    let w = World::new();
    let mut rofi = w.rofi();

    // The first page tells rofi how to report, and shows the top of home.
    let first = rofi.page_where("the top of home", |p| texts(p).len() >= 2);
    assert_eq!(first["input action"], "send");
    assert!(
        first["event format"]
            .as_str()
            .unwrap()
            .contains("data_escaped")
    );
    assert!(texts(&first)[0].starts_with("Projects"));

    // Typing narrows the list (the walk may still be running: wait for it).
    rofi.send("input change", "zeta", "");
    let narrowed = rofi.page_where("only zeta.txt", |p| {
        texts(p).len() == 1 && texts(p)[0].starts_with("zeta.txt")
    });

    // Alt+Return shows that file's actions; "Open" runs xdg-open and closes.
    rofi.send("custom key", "1", &row_of(&narrowed, "zeta.txt"));
    let actions = rofi.page_where("the actions", |p| {
        texts(p).first().is_some_and(|t| t == "← back")
    });
    assert_eq!(texts(&actions), ["← back", "Open"]);
    rofi.send("select entry", "Open", &row_of(&actions, "Open"));
    assert!(rofi.wait_exit(), "rofi closes once the action is done");
    let opened = std::fs::read_to_string(w.p("opened")).unwrap();
    assert_eq!(opened, format!("{}\n", w.p("home/zeta.txt").display()));
}

#[test]
fn enter_on_a_folder_browses_it_and_dot_dot_comes_back() {
    let w = World::new();
    let mut rofi = w.rofi();
    let first = rofi.page_where("the top of home", |p| texts(p).len() >= 2);

    rofi.send("select entry", "Projects", &row_of(&first, "Projects"));
    let projects = w.p("home/Projects").display().to_string();
    let inside = rofi.page_where("the folder's contents and a way up", |p| {
        p["prompt"] == projects.as_str() && texts(p).len() == 2
    });
    assert!(texts(&inside)[0].starts_with("manifold"));
    assert_eq!(texts(&inside)[1], "..");

    // Enter on ".." lists the parent (the home folder) again.
    rofi.send("select entry", "..", &row_of(&inside, ".."));
    let home = w.p("home").display().to_string();
    rofi.page_where("the parent folder", |p| {
        p["prompt"] == home.as_str() && texts(p).iter().any(|t| t.starts_with("Projects"))
    });
    // Closing rofi (stdin ends) ends the process cleanly.
    drop(rofi.stdin);
    assert!(rofi.child.wait().unwrap().success());
}

#[test]
fn a_failing_action_is_a_message_not_a_crash() {
    let w = World::new();
    // No xdg-open on PATH: files have no actions, so acting on one fails.
    std::fs::remove_file(w.p("bin/xdg-open")).unwrap();
    let mut rofi = w.rofi();
    let first = rofi.page_where("a file", |p| {
        texts(p).iter().any(|t| t.starts_with("zeta.txt"))
    });
    rofi.send("select entry", "zeta.txt", &row_of(&first, "zeta.txt"));
    let shown = rofi.page_where("the error", |p| p["message"].as_str().is_some());
    assert!(shown["message"].as_str().unwrap().contains("zeta.txt"));
    assert!(rofi.child.try_wait().unwrap().is_none(), "still running");
    let _ = rofi.child.kill();
}

#[test]
fn a_prefix_puts_the_scope_in_the_prompt_and_deleting_it_takes_it_out() {
    let w = World::new();
    let mut rofi = w.rofi();
    rofi.page_where("the top of home", |p| texts(p).len() >= 2);

    rofi.send("input change", ">echo hi", "");
    let page = rofi.page_where("the command prompt", |p| p["prompt"] == "Run a command");
    assert!(texts(&page)[0].starts_with("echo hi"), "{:?}", texts(&page));

    rofi.send("input change", "zeta", "");
    rofi.page_where("the usual prompt and the file", |p| {
        p["prompt"] == "manifold" && texts(p).iter().any(|t| t.starts_with("zeta.txt"))
    });
}

#[test]
fn showing_a_commands_output_empties_the_entry_box_and_is_not_filtered_by_it() {
    let w = World::new();
    let mut rofi = w.rofi();
    rofi.page_where("the top of home", |p| texts(p).len() >= 2);

    rofi.send("input change", ">echo hi", "");
    let typed = rofi.page_where("the typed command", |p| {
        p["prompt"] == "Run a command" && texts(p).first().is_some_and(|t| t.starts_with("echo hi"))
    });
    rofi.send("custom key", "1", &row_of(&typed, "echo hi"));
    // The page opens with the row's default action; the rest follow in a moment.
    let opened = rofi.page_where("the actions", |p| {
        texts(p).first().is_some_and(|t| t == "← back")
    });
    assert_eq!(opened["input"], "", "the actions page empties the box");
    let actions = rofi.page_where("the whole list of actions", |p| {
        texts(p).iter().any(|t| t.starts_with("Run and show"))
    });
    rofi.send(
        "select entry",
        "Run and show output",
        &row_of(&actions, "Run and show"),
    );

    // The page sent on entering the output page empties the box; the pages
    // after it list the output (not just the status row and "..", which is
    // what filtering by "> echo hi" left).
    rofi.page_where("the page that empties the box", |p| p["input"] == "");
    let output = rofi.page_where("the output page", |p| texts(p).iter().any(|t| t == "hi"));
    assert!(
        texts(&output)[0].starts_with("exited (0)"),
        "{:?}",
        texts(&output)
    );

    // rofi puts the old text back and reports it as typed: not a search, and
    // the box is emptied again.
    rofi.send("input change", ">echo hi", "");
    let again = rofi.page_where("the box emptied again", |p| p["input"] == "");
    assert!(
        texts(&again).iter().any(|t| t == "hi"),
        "{:?}",
        texts(&again)
    );
}

/// Every regular file under `dir` whose bytes contain `needle`.
fn files_containing(dir: &std::path::Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                todo.push(path);
            } else if kind.is_file()
                && std::fs::read(&path)
                    .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            {
                found.push(path);
            }
        }
    }
    found
}

/// Type `text` in rofi, press Return on the typed command, and wait until
/// rofi closes (the run was started and the use recorded).
fn run_typed(w: &World, text: &str, label: &str) {
    let mut rofi = w.rofi();
    rofi.page_where("the top of home", |p| texts(p).len() >= 2);
    rofi.send("input change", text, "");
    let page = rofi.page_where("the typed command", |p| {
        p["prompt"] == "Run a command" && texts(p).first().is_some_and(|t| t.starts_with(label))
    });
    rofi.send("select entry", label, &row_of(&page, label));
    assert!(rofi.wait_exit(), "rofi closes once the command has started");
}

#[test]
fn a_private_command_leaves_no_trace_in_any_file_the_daemon_keeps() {
    let w = World::new();
    // Not private: remembered in both files, so the scan below can find things.
    run_typed(&w, ">echo visible-9f3a", "echo visible-9f3a");
    // Private: a space after the separator space. Run the way rofi does.
    run_typed(&w, ">  echo hunter2-7c1d", " echo hunter2-7c1d");

    let ran = w.p("run/manifold/manifold.sock").exists();
    assert!(ran, "the daemon is still up");
    let state = w.p("state");
    assert!(
        !files_containing(&state, "visible-9f3a").is_empty(),
        "the control command was remembered, so the scan can see files"
    );
    for dir in ["state", "config", "home", "data", "run"] {
        let leaked = files_containing(&w.p(dir), "hunter2-7c1d");
        assert!(leaked.is_empty(), "the secret is in {leaked:?}");
    }
}
