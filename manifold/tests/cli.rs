//! Command-line behaviour that isn't about one domain.

mod common;

use manifold_core::Client;
use manifold_core::signal;
use std::path::PathBuf;
use std::process::{Command, Output};

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["run", "state", "data/applications", "bin", "config", "home"] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn env<'a>(&self, c: &'a mut Command) -> &'a mut Command {
        c.env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", self.p("bin"))
            .env_remove("ROFI_PLUGIN_PATH")
    }

    fn manifold(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_manifold"));
        c.args(args);
        self.env(&mut c).output().unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Shut the daemon down, then kill whatever the test left running.
        common::reap(&self.p("run"));
    }
}

#[test]
fn a_closed_pipe_ends_the_command_quietly_instead_of_panicking() {
    let w = World::new();
    // More output than a pipe holds, so the write after `head` exits fails.
    for n in 0..4000 {
        std::fs::write(
            w.p(&format!("home/a-fairly-long-file-name-number-{n:05}.txt")),
            "",
        )
        .unwrap();
    }
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(format!(
        "{} list files | head -1",
        env!("CARGO_BIN_EXE_manifold")
    ));
    // `head` has to be found; there is still no rofi in /usr/bin that matters here.
    let out = w.env(&mut c).env("PATH", "/usr/bin:/bin").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).lines().count() == 1);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "{stderr}"
    );
    // And the daemon survived the client hanging up.
    assert!(w.manifold(&["status"]).status.success());
}

#[test]
fn doctor_says_what_the_rofi_frontend_needs() {
    let w = World::new();
    // The private PATH has no rofi. Whether the plugin is found depends on
    // the machine running the test (unit tests cover both outcomes), so only
    // its presence in the output is checked.
    let out = String::from_utf8(w.manifold(&["doctor"]).stdout).unwrap();
    assert!(out.contains("missing  rofi: not found on PATH"), "{out}");
    assert!(out.contains("rofi-blocks: "), "{out}");
    assert!(out.contains("the command line still works"), "{out}");
    // The same lines are in --json, so scripts see them too.
    let json = String::from_utf8(w.manifold(&["doctor", "--json"]).stdout).unwrap();
    assert!(json.contains("\"name\":\"rofi-blocks\""), "{json}");
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Like `manifold`, but with a PATH that has a real `sh` (commands run under it).
fn with_sh(w: &World, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_manifold"));
    c.args(args);
    w.env(&mut c).env("PATH", "/usr/bin:/bin");
    c.output().unwrap()
}

#[test]
fn search_literal_matches_the_typed_characters_and_never_expands_a_prefix() {
    let w = World::new();
    let expanded = text(&with_sh(&w, &["search", ">echo hi"]));
    assert!(expanded.contains("command:echo hi"), "{expanded}");
    let literal = text(&with_sh(&w, &["search", "--literal", ">echo hi"]));
    assert!(!literal.contains("command:"), "{literal}");
}

#[test]
fn a_prefix_turns_a_search_into_a_command_that_runs_and_is_listed() {
    let w = World::new();
    let mark = w.p("home/mark");

    // With the prefix, the typed line is the first result and can be run.
    let found = with_sh(&w, &["search", ">", "echo", "hi"]);
    let out = text(&found);
    assert!(
        out.contains("echo hi") && out.contains("command:echo hi"),
        "{out}"
    );
    // Without it, nothing becomes a command.
    let plain = text(&with_sh(&w, &["search", "echo", "hi"]));
    assert!(!plain.contains("command:"), "{plain}");

    let line = format!("touch {}", mark.display());
    let id = format!("command:{line}");
    let acted = with_sh(&w, &["act", &id]);
    assert!(acted.status.success(), "{}", text(&acted));
    for _ in 0..100 {
        if mark.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(mark.exists(), "the command did not run");

    // It is now an invocation, and the JSON search names the scope.
    let mut listed = String::new();
    for _ in 0..100 {
        listed = text(&with_sh(&w, &["list", "commands"]));
        if listed.contains(&line) && !listed.contains("running") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(listed.contains(&line), "{listed}");
    let json = text(&with_sh(&w, &["--json", "search", ">", "x"]));
    assert!(json.contains(r#""label":"Run a command""#), "{json}");
}

#[test]
fn init_lua_can_rebind_the_prefix_and_a_typo_names_what_is_known() {
    let w = World::new();
    std::fs::create_dir_all(w.p("config/manifold")).unwrap();
    let config = w.p("config/manifold/init.lua");

    std::fs::write(
        &config,
        r#"manifold.settings{ prefixes = { commands = "!" } }"#,
    )
    .unwrap();
    let reloaded = with_sh(&w, &["reload"]);
    assert!(reloaded.status.success(), "{}", text(&reloaded));
    assert!(text(&with_sh(&w, &["search", "!echo", "hi"])).contains("command:echo hi"));
    assert!(!text(&with_sh(&w, &["search", ">echo", "hi"])).contains("command:"));
    assert!(text(&with_sh(&w, &["doctor"])).contains("! narrows a query to 'commands'"));

    std::fs::write(
        &config,
        r#"manifold.settings{ prefixes = { comands = "!" } }"#,
    )
    .unwrap();
    let bad = with_sh(&w, &["reload"]);
    assert!(!bad.status.success());
    let message = text(&bad);
    assert!(
        message.contains("no prefix named 'comands'") && message.contains("known: commands"),
        "{message}"
    );
    // The old setup keeps running.
    assert!(text(&with_sh(&w, &["search", "!echo", "hi"])).contains("command:echo hi"));
}

fn alive(pid: i64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .contains(") Z ")
}

#[test]
fn show_prints_where_to_browse_and_the_output_page_lists_the_lines() {
    let w = World::new();
    let acted = with_sh(&w, &["act", "command:echo from-show", "show"]);
    assert!(acted.status.success(), "{}", text(&acted));
    let out = text(&acted);
    let run = out
        .trim()
        .strip_prefix("browse: ")
        .expect("browse: <id>")
        .to_string();

    let page = text(&with_sh(&w, &["list", "commands", "--in", &run]));
    assert!(
        page.contains("exited (0)") && page.contains("from-show"),
        "{page}"
    );
    // Stop on an ended run says why not; rerun works and browses the new run.
    let stop = with_sh(&w, &["act", &run, "stop"]);
    assert!(!stop.status.success());
    let again = text(&with_sh(&w, &["act", &run, "rerun"]));
    assert!(
        again.starts_with("browse: run:") && !again.contains(&run),
        "{again}"
    );
}

#[test]
fn stopping_the_daemon_stops_runs_that_show_output_but_not_plain_runs() {
    let w = World::new();
    with_sh(&w, &["act", "command:sleep 30", "show"]);
    with_sh(&w, &["act", "command:sleep 31"]);
    let json = text(&with_sh(&w, &["--json", "list", "commands"]));
    let items: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    let pid_of = |line: &str| {
        items["items"]
            .as_array()
            .unwrap()
            .iter()
            // The remembered command has the same label but no process.
            .find(|i| i["label"] == line && i["properties"]["pid"].is_i64())
            .unwrap()["properties"]["pid"]
            .as_i64()
            .unwrap()
    };
    let (shown, plain) = (pid_of("sleep 30"), pid_of("sleep 31"));
    assert!(alive(shown) && alive(plain));

    // Stop the daemon (as a reinstall would).
    let mut c = Client::connect(&w.p("run/manifold/manifold.sock")).unwrap();
    c.hello("test", "test").unwrap();
    let _ = c.shutdown();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while alive(shown) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        !alive(shown),
        "a run that shows output must not outlive the daemon"
    );
    assert!(alive(plain), "a plain run must survive the daemon");
    signal::kill_group(plain, libc::SIGTERM).unwrap();
}

/// The daemon's pid, from `status`.
fn daemon_pid(w: &World) -> i32 {
    let out = with_sh(w, &["status", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["pid"].as_i64().unwrap() as i32
}

fn run_pid(w: &World, line: &str) -> i64 {
    let json = text(&with_sh(w, &["--json", "list", "commands"]));
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "invocation" && i["label"] == line)
        .unwrap()["properties"]["pid"]
        .as_i64()
        .unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A termination signal is a requested shutdown: the daemon exits, the socket
/// is removed, runs that show output are stopped, plain runs keep going.
fn signal_the_daemon(signal: i32) {
    let w = World::new();
    let daemon = daemon_pid(&w);
    with_sh(&w, &["act", "command:sleep 30", "show"]);
    with_sh(&w, &["act", "command:sleep 31"]);
    let (shown, plain) = (run_pid(&w, "sleep 30"), run_pid(&w, "sleep 31"));
    assert!(alive(shown) && alive(plain));

    // The daemon this test started (its pid from `status`).
    signal::kill_process(daemon, signal).unwrap();
    wait_until("the daemon to exit", || !alive(daemon.into()));
    assert!(
        !w.p("run/manifold/manifold.sock").exists(),
        "the socket was left behind"
    );
    assert!(
        !alive(shown),
        "a run that shows output must not outlive the daemon"
    );
    assert!(alive(plain), "a plain run must survive the daemon");

    // Nothing the daemon started inherited its signal handling: the plain run
    // dies to an ordinary SIGTERM to its group.
    signal::kill_group(plain, libc::SIGTERM).unwrap();
    wait_until("the plain run to take SIGTERM", || !alive(plain));
}

#[test]
fn sigterm_is_a_requested_shutdown_like_a_reinstall() {
    signal_the_daemon(libc::SIGTERM);
}

#[test]
fn sigint_is_a_requested_shutdown_too() {
    signal_the_daemon(libc::SIGINT);
}

#[test]
fn a_client_after_a_signalled_shutdown_starts_a_fresh_daemon() {
    let w = World::new();
    let first = daemon_pid(&w);
    signal::kill_process(first, libc::SIGTERM).unwrap();
    wait_until("the daemon to exit", || !alive(first.into()));
    let second = daemon_pid(&w);
    assert_ne!(first, second);
}

#[test]
fn history_is_written_under_state_and_a_leading_space_is_left_out() {
    let w = World::new();
    assert!(
        with_sh(&w, &["act", "command:echo remembered"])
            .status
            .success()
    );
    assert!(
        with_sh(&w, &["act", "command: echo secret"])
            .status
            .success()
    );
    let file = w.p("state/manifold/commands.json");
    wait_until("the history file", || file.exists());
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert!(
        on_disk.contains("echo remembered") && !on_disk.contains("secret"),
        "{on_disk}"
    );
    // The bare prompt offers what you ran before.
    let prompt = text(&with_sh(&w, &["search", ">"]));
    assert!(prompt.contains("command:echo remembered"), "{prompt}");
    assert!(!prompt.contains("secret"), "{prompt}");
    // And it is still there after the daemon restarts.
    let daemon = daemon_pid(&w);
    signal::kill_process(daemon, libc::SIGTERM).unwrap();
    wait_until("the daemon to exit", || !alive(daemon.into()));
    assert!(text(&with_sh(&w, &["search", ">"])).contains("command:echo remembered"));
}

#[test]
fn init_lua_can_choose_the_default_action_and_doctor_lists_it() {
    let w = World::new();
    std::fs::create_dir_all(w.p("config/manifold")).unwrap();
    let config = w.p("config/manifold/init.lua");

    // By default `run` starts it and there is nothing to browse.
    assert_eq!(text(&with_sh(&w, &["act", "command:echo hi"])).trim(), "");

    std::fs::write(
        &config,
        r#"manifold.default{ domain = "commands", type = "command", action = "show" }"#,
    )
    .unwrap();
    assert!(with_sh(&w, &["reload"]).status.success());
    let shown = text(&with_sh(&w, &["act", "command:echo hi"]));
    assert!(shown.starts_with("browse: run:"), "{shown}");
    let doctor = text(&with_sh(&w, &["doctor"]));
    assert!(
        doctor.contains("commands/command: 'show' (set by configuration)"),
        "{doctor}"
    );

    // Two choices for one kind fail the reload and say so; the old one stays.
    std::fs::write(
        &config,
        r#"manifold.default{ domain = "commands", type = "command", action = "show" }
           manifold.default{ domain = "commands", type = "command", action = "run" }"#,
    )
    .unwrap();
    let bad = with_sh(&w, &["reload"]);
    assert!(!bad.status.success());
    assert!(
        text(&bad).contains("commands/command already has default 'show'"),
        "{}",
        text(&bad)
    );
    assert!(text(&with_sh(&w, &["act", "command:echo hi"])).starts_with("browse:"));
}

#[test]
fn init_lua_can_choose_the_shell_and_doctor_says_when_it_is_missing() {
    let w = World::new();
    std::fs::create_dir_all(w.p("config/manifold")).unwrap();
    let config = w.p("config/manifold/init.lua");
    let log = w.p("home/shell-log");
    let wrapper = w.p("home/myshell");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"$@\" >> {}\nexec /bin/sh \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(
        &config,
        format!(
            r#"manifold.settings{{ shell = {{ "{}", "-c" }} }}"#,
            wrapper.display()
        ),
    )
    .unwrap();
    assert!(with_sh(&w, &["reload"]).status.success());
    assert!(
        with_sh(&w, &["act", "command:echo via-wrapper"])
            .status
            .success()
    );
    wait_until("the wrapper to run", || log.exists());
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "-c echo via-wrapper"
    );

    std::fs::write(
        &config,
        r#"manifold.settings{ shell = "/nonexistent/sh -c" }"#,
    )
    .unwrap();
    assert!(with_sh(&w, &["reload"]).status.success());
    let doctor = text(&with_sh(&w, &["doctor"]));
    assert!(
        doctor.contains("missing") && doctor.contains("/nonexistent/sh -c' not found"),
        "{doctor}"
    );
    let failed = with_sh(&w, &["act", "command:echo nope"]);
    assert!(!failed.status.success());
    // Not offered, so not refused later: there is nothing to act with.
    assert!(
        text(&failed).contains("has no actions available"),
        "{}",
        text(&failed)
    );
}

/// A failing test must not leave a daemon or a command behind: the guard in
/// `World` kills them when the test unwinds.
#[test]
fn a_panicking_test_leaves_nothing_running() {
    let runtime = std::sync::Mutex::new(None);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let w = World::new();
        *runtime.lock().unwrap() = Some(w.p("run"));
        with_sh(&w, &["act", "command:sleep 40", "show"]);
        with_sh(&w, &["act", "command:sleep 41"]);
        // Precondition: the daemon and both runs exist.
        assert!(common::leftovers(&w.p("run")).len() >= 3);
        panic!("a test that fails with processes running");
    }));
    assert!(outcome.is_err());
    let runtime = runtime.lock().unwrap().take().unwrap();
    assert_eq!(
        common::leftovers(&runtime),
        Vec::<i32>::new(),
        "a panicking test left processes running"
    );
}

/// The same for a test that is stopped half way through, with a plain run
/// that has set up its own process group (as every run does).
#[test]
fn the_guard_also_kills_a_run_whose_daemon_is_already_gone() {
    let w = World::new();
    let daemon = daemon_pid(&w);
    with_sh(&w, &["act", "command:sleep 42"]);
    signal::kill_process(daemon, libc::SIGTERM).unwrap();
    wait_until("the daemon to exit", || !alive(daemon.into()));
    // The plain run is an orphan now; only the guard can find it.
    assert!(!common::leftovers(&w.p("run")).is_empty());
    common::reap(&w.p("run"));
    assert!(common::leftovers(&w.p("run")).is_empty());
}

#[test]
fn a_usage_file_written_by_0_2_0_loses_its_private_commands_when_the_daemon_starts() {
    let w = World::new();
    std::fs::create_dir_all(w.p("state/manifold")).unwrap();
    let file = w.p("state/manifold/usage.json");
    std::fs::write(
        &file,
        r#"{"counts":{"command: echo old-secret-5e2":3,"command:echo kept":2,"app:a.desktop":1}}"#,
    )
    .unwrap();
    assert!(with_sh(&w, &["status"]).status.success());
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("old-secret-5e2"), "{text}");
    assert!(
        text.contains("command:echo kept") && text.contains("app:a.desktop"),
        "{text}"
    );
}

fn json_of(out: &Output) -> serde_json::Value {
    assert!(out.status.success(), "{}", text(out));
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(out)))
}

#[test]
fn search_with_a_scope_gives_exactly_what_the_prefix_gives() {
    let w = World::new();
    // The prefixed forms (with and without the separating space) and the
    // explicit scope are the same query, stable or ranked, explained or not.
    for flags in [&[][..], &["--order", "ranked", "--explain"][..]] {
        let run = |args: &[&str]| {
            let mut all = vec!["--json", "search"];
            all.extend(flags);
            all.extend(args);
            json_of(&with_sh(&w, &all))
        };
        let a = run(&[">echo hi"]);
        let b = run(&["> echo hi"]);
        let c = run(&["--scope", "commands:prompt", "echo hi"]);
        assert_eq!(a, b, "the separating space is not part of the text");
        assert_eq!(a, c, "--scope is the prefix, said directly ({flags:?})");
        assert_eq!(c["scope"]["id"], "commands:prompt");
        assert!(!a["items"].as_array().unwrap().is_empty(), "{a}");
    }
    // A folder is a scope too, and `list <domain> --in` is the same query.
    let docs = w.p("home/docs");
    std::fs::create_dir_all(&docs).unwrap();
    for name in ["notes.txt", "other.txt"] {
        std::fs::write(docs.join(name), "").unwrap();
    }
    let docs = docs.to_str().unwrap();
    let inside = json_of(&with_sh(
        &w,
        &["--json", "search", "--scope", docs, "notes"],
    ));
    let listed = json_of(&with_sh(
        &w,
        &["--json", "list", "files", "--in", docs, "notes"],
    ));
    assert_eq!(inside, listed);
    let ids: Vec<_> = inside["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [format!("{docs}/notes.txt")],
        "the words filter what is inside"
    );
    // A scope in one domain is not a place in another: said, not ignored.
    let wrong = with_sh(&w, &["search", "--scope", docs, "--domain", "apps", "x"]);
    assert!(!wrong.status.success());
    assert!(
        text(&wrong).contains("is in the files domain, not 'apps'"),
        "{}",
        text(&wrong)
    );
    // Explaining needs the ranks that only a ranked query has.
    let bad = with_sh(&w, &["search", "--explain", "x"]);
    assert!(!bad.status.success());
    assert!(text(&bad).contains("needs order=ranked"), "{}", text(&bad));
}

#[test]
fn item_prefixes_scopes_and_shutdown_are_commands() {
    let w = World::new();
    // One item by id, with its actions; a missing one is an error (and JSON null).
    let item = json_of(&with_sh(&w, &["--json", "item", "commands:prompt"]));
    assert_eq!(item["id"], "commands:prompt");
    assert_eq!(item["label"], "Run a command");
    // A command by its id has the actions `act` would offer.
    let command = json_of(&with_sh(&w, &["--json", "item", "command:echo hi"]));
    assert_eq!(command["id"], "command:echo hi");
    assert!(
        command["actions"].as_array().is_some_and(|a| !a.is_empty()),
        "{command}"
    );
    let missing = with_sh(&w, &["item", "nothing:here"]);
    assert!(!missing.status.success());
    assert!(
        text(&missing).contains("no item has the id 'nothing:here'"),
        "{}",
        text(&missing)
    );

    // The prefix table, as data.
    let prefixes = json_of(&with_sh(&w, &["--json", "prefixes"]));
    let commands = &prefixes.as_array().unwrap()[0];
    assert_eq!(commands["name"], "commands");
    assert_eq!(commands["text"], ">");
    assert_eq!(commands["default_text"], ">");
    assert_eq!(commands["scope"], "commands:prompt");
    assert_eq!(commands["provider"], "commands");
    assert_eq!(commands["source"], "default");
    assert_eq!(commands["removed"], false);
    // The scopes there are, found without parsing anything.
    let scopes = json_of(&with_sh(&w, &["--json", "scopes"]));
    let prompt = scopes
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "commands:prompt")
        .expect("the prompt is a scope");
    assert_eq!(prompt["prefixes"], serde_json::json!([">"]));
    assert!(text(&with_sh(&w, &["prefixes"])).contains("commands"));

    // Lua rebinding is visible: the text in force, the default, and the source.
    std::fs::create_dir_all(w.p("config/manifold")).unwrap();
    std::fs::write(
        w.p("config/manifold/init.lua"),
        "manifold.settings{ prefixes = { commands = '!' } }",
    )
    .unwrap();
    assert!(w.manifold(&["reload"]).status.success());
    let rebound = json_of(&with_sh(&w, &["--json", "prefixes"]));
    let c = &rebound.as_array().unwrap()[0];
    assert_eq!(
        (
            c["text"].as_str(),
            c["default_text"].as_str(),
            c["source"].as_str()
        ),
        (Some("!"), Some(">"), Some("configured"))
    );
    std::fs::write(
        w.p("config/manifold/init.lua"),
        "manifold.settings{ prefixes = { commands = false } }",
    )
    .unwrap();
    assert!(w.manifold(&["reload"]).status.success());
    let removed = json_of(&with_sh(&w, &["--json", "prefixes"]));
    let c = &removed.as_array().unwrap()[0];
    assert_eq!(
        (c["text"].is_null(), c["removed"].as_bool()),
        (true, Some(true))
    );
    // The scope is still there to be named directly, with no prefix.
    let scopes = json_of(&with_sh(&w, &["--json", "scopes"]));
    let prompt = scopes
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "commands:prompt")
        .unwrap();
    assert_eq!(prompt["prefixes"], serde_json::json!([]));

    // shutdown stops the daemon, and with none running it is quiet success.
    assert!(w.manifold(&["shutdown"]).status.success());
    let socket = w.p("run/manifold/manifold.sock");
    assert!(!socket.exists(), "the socket is gone after shutdown");
    let again = w.manifold(&["shutdown"]);
    assert!(again.status.success() && again.stdout.is_empty() && again.stderr.is_empty());
    assert!(
        !socket.exists(),
        "shutdown with none running starts nothing"
    );
}

#[test]
fn the_root_is_an_item_and_an_unreadable_folder_is_an_error_not_an_empty_list() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let root = json_of(&with_sh(&w, &["--json", "item", "/"]));
    assert_eq!(
        (root["id"].as_str(), root["label"].as_str()),
        (Some("/"), Some("/"))
    );
    // Browsing up from a top folder ends at a place that exists.
    let up = json_of(&with_sh(&w, &["--json", "list", "files", "--in", "/tmp"]));
    assert_eq!(up["parent"], "/");
    assert!(with_sh(&w, &["item", "/"]).status.success());

    let locked = w.p("home/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable_anyway = std::fs::read_dir(&locked).is_ok();
    let out = with_sh(&w, &["list", "files", "--in", locked.to_str().unwrap()]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable_anyway {
        eprintln!("skipped: this user can read a mode-000 folder");
        return;
    }
    assert!(!out.status.success());
    assert!(
        text(&out).contains("cannot read") && text(&out).contains("permission denied"),
        "{}",
        text(&out)
    );
}

#[test]
fn a_run_id_survives_a_reload_but_not_a_new_daemon() {
    let w = World::new();
    let shown = with_sh(&w, &["act", "command:echo hi", "show"]);
    let out = String::from_utf8_lossy(&shown.stdout).into_owned();
    let id = out
        .trim()
        .strip_prefix("browse: ")
        .unwrap_or_else(|| panic!("{}", text(&shown)))
        .to_string();
    assert!(id.starts_with("run:"), "{id}");
    assert!(with_sh(&w, &["item", &id]).status.success());
    // Reload rebuilds the engine but the store is shared: the same run.
    assert!(w.manifold(&["reload"]).status.success());
    assert!(
        with_sh(&w, &["item", &id]).status.success(),
        "{id} after reload"
    );
    // A new daemon is a new incarnation: the old id names nothing, and a saved
    // `stop` or `rerun` on it cannot hit another command.
    assert!(w.manifold(&["shutdown"]).status.success());
    let again = with_sh(&w, &["item", &id]);
    assert!(
        !again.status.success(),
        "the old id must not resolve: {}",
        text(&again)
    );
    let rerun = with_sh(&w, &["act", &id, "rerun"]);
    assert!(!rerun.status.success());
    let second = with_sh(&w, &["act", "command:echo hi", "show"]);
    let second = String::from_utf8_lossy(&second.stdout)
        .trim()
        .strip_prefix("browse: ")
        .unwrap()
        .to_string();
    assert_ne!(second, id, "the first run of a new daemon has its own id");
}
