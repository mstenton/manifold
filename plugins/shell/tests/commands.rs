//! The shell plugin through the real engine. Only harmless commands run
//! (echo, true, false, sleep, touch inside a temporary directory).

use manifold_core::engine::Engine;
use manifold_core::{Adapter, Cancel, Context, Item, Registry};
use manifold_domains::commands::{self as cmd, CommandsAdapter};
use manifold_plugin_shell::{Settings, Store, TerminalWrap, register};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The engine, plus a guard that kills every run still going when the test
/// ends, however it ends (a panic included).
struct Rig {
    engine: Engine,
    store: Arc<Store>,
}

impl std::ops::Deref for Rig {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.engine
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.store.kill_all_for_tests();
    }
}

fn engine(terminal: Option<TerminalWrap>) -> Rig {
    engine_with(None, terminal)
}

fn engine_with(shell: Option<Vec<String>>, terminal: Option<TerminalWrap>) -> Rig {
    let store = Arc::new(Store::default());
    let registry = register(
        Registry::new(),
        Settings {
            terminal,
            shell,
            store: Some(Arc::clone(&store)),
        },
    )
    .unwrap()
    .adapter(Arc::new(CommandsAdapter) as Arc<dyn Adapter>);
    Rig {
        engine: Engine::new(registry),
        store,
    }
}

/// A stand-in terminal: runs what it is given, and leaves a note first.
fn fake_terminal(note: PathBuf) -> TerminalWrap {
    Arc::new(move |command: &[String]| {
        let mut argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo terminal > {}; exec \"$@\"", note.display()),
            "sh".into(),
        ];
        argv.extend(command.iter().cloned());
        argv
    })
}

fn ask(engine: &Engine, text: &str, domain: Option<&str>) -> Vec<Item> {
    let mut items = Vec::new();
    let outcome = engine.query(text, domain, None, &Cancel::new(), &mut |b| items.extend(b));
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    items
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn state_of(engine: &Engine, line: &str) -> Option<(String, Option<i64>)> {
    ask(engine, "", Some("commands"))
        .into_iter()
        .find(|i| i.kind == "invocation" && i.label == line)
        .map(|i| {
            (
                i.properties["state"].as_str().unwrap().to_string(),
                i.properties.get("exit_code").and_then(|c| c.as_i64()),
            )
        })
}

fn kill(engine: &Engine, line: &str) {
    if let Some(item) = ask(engine, "", Some("commands"))
        .into_iter()
        .find(|i| i.kind == "invocation" && i.label == line)
    {
        let pid = item.properties["pid"].as_i64().unwrap();
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
    }
}

#[test]
fn a_prefixed_query_offers_the_typed_command_first_with_run_as_the_default() {
    let e = engine(None);
    let mut items = Vec::new();
    let outcome = e.query(">echo hi", None, None, &Cancel::new(), &mut |b| {
        items.extend(b)
    });
    assert_eq!(outcome.scope.unwrap().label, "Run a command");
    assert_eq!(items[0].label, "echo hi");
    assert_eq!(items[0].id, "command:echo hi");
    let actions: Vec<_> = items[0]
        .actions
        .iter()
        .map(|a| (a.id.as_str(), a.default))
        .collect();
    // No terminal here, so only run is offered (the quiet removal).
    assert_eq!(actions, [("run", true), ("show", false)]);
}

#[test]
fn without_the_prefix_a_query_never_becomes_a_command() {
    let e = engine(None);
    assert!(ask(&e, "echo hi", None).is_empty());
    assert!(ask(&e, "echo hi", Some("apps")).is_empty());
    // Even a query that scopes to nothing in this domain finds no command.
    assert!(ask(&e, "ls", Some("commands")).is_empty());
}

#[test]
fn run_starts_the_line_under_sh_and_records_how_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let mark = dir.path().join("mark");
    let e = engine(None);
    let ok = format!("echo hello > {}", mark.display());
    e.act(&cmd::command_id(&ok), None, &Context::default())
        .unwrap();
    wait_for("the command to write", || read(&mark) == "hello\n");
    wait_for("it to be recorded as ended", || {
        state_of(&e, &ok) == Some(("exited".into(), Some(0)))
    });

    // A shell feature works (it is `sh -c`), and a failing command is "failed".
    e.act("command:false", None, &Context::default()).unwrap();
    wait_for("false to end", || {
        state_of(&e, "false") == Some(("failed".into(), Some(1)))
    });
    e.act("command:exit 7", None, &Context::default()).unwrap();
    wait_for("exit 7 to end", || {
        state_of(&e, "exit 7") == Some(("failed".into(), Some(7)))
    });
}

#[test]
fn running_invocations_are_listed_first_and_after_the_typed_command() {
    let e = engine(None);
    e.act("command:true", None, &Context::default()).unwrap();
    wait_for("true to end", || {
        state_of(&e, "true").is_some_and(|s| s.0 == "exited")
    });
    e.act("command:sleep 5", None, &Context::default()).unwrap();

    let list: Vec<_> = ask(&e, "", Some("commands"))
        .into_iter()
        .filter(|i| i.kind == "invocation")
        .collect();
    let labels: Vec<_> = list.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, ["sleep 5", "true"], "running first, then ended");
    assert!(list.iter().all(|i| i.kind == "invocation"));
    assert_eq!(state_of(&e, "sleep 5").unwrap().0, "running");

    // In the prompt: what you typed leads, then matching invocations.
    let mut items = Vec::new();
    e.query(">sleep", None, None, &Cancel::new(), &mut |b| {
        items.extend(b)
    });
    let labels: Vec<_> = items
        .iter()
        .map(|i| (i.kind.as_str(), i.label.as_str()))
        .collect();
    // The typed line, the run, then the remembered command (history).
    assert_eq!(
        labels,
        [
            ("command", "sleep"),
            ("invocation", "sleep 5"),
            ("command", "sleep 5")
        ]
    );
    // An invocation's parent is the prompt, so a client can offer "back".
    kill(&e, "sleep 5");
}

#[test]
fn the_clients_environment_and_directory_reach_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("here");
    std::fs::create_dir(&cwd).unwrap();
    let mark = dir.path().join("mark");
    let e = engine(None);
    let context = Context {
        env: Some(
            [
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("FROM_CLIENT".to_string(), "yes".to_string()),
            ]
            .into(),
        ),
        cwd: Some(cwd.display().to_string()),
    };
    let line = format!(
        "echo $FROM_CLIENT ${{DAEMON_ONLY:-unset}} $(pwd) > {}",
        mark.display()
    );
    e.act(&cmd::command_id(&line), None, &context).unwrap();
    wait_for("the command to write", || !read(&mark).is_empty());
    assert_eq!(read(&mark).trim(), format!("yes unset {}", cwd.display()));
}

#[test]
fn the_terminal_action_is_offered_only_with_a_terminal_and_runs_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let (note, mark) = (dir.path().join("note"), dir.path().join("mark"));
    let e = engine(Some(fake_terminal(note.clone())));
    let line = format!("echo inside > {}", mark.display());
    let mut items = Vec::new();
    e.query(&format!(">{line}"), None, None, &Cancel::new(), &mut |b| {
        items.extend(b)
    });
    let actions: Vec<_> = items[0].actions.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(actions, ["run", "show", "terminal"]);
    e.act(&items[0].id, Some("terminal"), &Context::default())
        .unwrap();
    wait_for("the terminal to run it", || read(&mark) == "inside\n");
    assert_eq!(read(&note), "terminal\n");
}

#[test]
fn bad_ids_and_empty_lines_are_refused_with_a_message() {
    let e = engine(None);
    for bad in ["command:", "command:   ", "run:nope"] {
        let err = e.act(bad, None, &Context::default()).unwrap_err();
        assert!(err.contains("no such item"), "{bad}: {err}");
    }
    // The prompt itself has nothing to do.
    let err = e
        .act(cmd::PROMPT_ID, None, &Context::default())
        .unwrap_err();
    assert!(err.contains("no actions"), "{err}");
}

#[test]
fn doctor_reports_the_shell_the_runs_and_a_missing_terminal() {
    let e = engine(None);
    let checks = e.doctor();
    let named = |n: &str| {
        checks
            .iter()
            .find(|c| c.name == n)
            .unwrap_or_else(|| panic!("{n}"))
    };
    assert!(named("shell").detail.contains("sh -c"));
    assert!(named("commands").detail.contains("0 running"));
    assert!(
        named("commands in a terminal")
            .cost
            .as_deref()
            .unwrap()
            .contains("not offered")
    );
    assert!(
        checks
            .iter()
            .any(|c| c.name == "prefix" && c.detail.contains("> narrows"))
    );
    let with = engine(Some(fake_terminal("/dev/null".into())));
    assert!(
        with.doctor()
            .iter()
            .all(|c| c.name != "commands in a terminal")
    );
}

#[test]
fn a_missing_shell_removes_run_show_and_terminal_instead_of_failing_later() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine_with(
        Some(vec!["no-such-shell-for-manifold".into(), "-c".into()]),
        Some(fake_terminal(dir.path().join("note"))),
    );
    let mut items = Vec::new();
    e.query(">echo hi", None, None, &Cancel::new(), &mut |b| {
        items.extend(b)
    });
    assert_eq!(items[0].id, cmd::command_id("echo hi"));
    assert!(items[0].actions.is_empty(), "{:?}", items[0].actions);
    // What `item` shows is what `act` accepts: nothing to name.
    for action in ["run", "show", "terminal"] {
        let err = e
            .act(&items[0].id, Some(action), &Context::default())
            .unwrap_err();
        assert!(err.contains("has no action"), "{action}: {err}");
    }
    let doctor = e.doctor();
    let shell = doctor.iter().find(|c| c.name == "shell").unwrap();
    assert!(
        shell.detail.contains("no-such-shell-for-manifold") && shell.detail.contains("PATH"),
        "{}",
        shell.detail
    );
}

#[test]
fn a_found_shell_is_run_by_its_absolute_path_whatever_the_clients_path_is() {
    // The shell is the daemon's choice, resolved once from the daemon's PATH.
    // A client whose PATH has no `sh` in it can still run a command.
    let dir = tempfile::tempdir().unwrap();
    let mark = dir.path().join("mark");
    let e = engine(None);
    let context = Context {
        env: Some([("PATH".to_string(), "/nonexistent".to_string())].into()),
        cwd: None,
    };
    let line = format!("echo ran > {}", mark.display());
    let items = ask(&e, &format!(">{line}"), None);
    assert!(items[0].actions.iter().any(|a| a.id == "run"));
    e.act(&items[0].id, Some("run"), &context).unwrap();
    wait_for("the command to run", || read(&mark) == "ran\n");
}

#[test]
fn the_command_line_inside_the_shell_is_looked_up_on_the_clients_path() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let tool = bin.join("manifold-test-tool");
    std::fs::write(&tool, "#!/bin/sh\necho from-tool\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mark = dir.path().join("mark");
    let e = engine(None);
    let context = Context {
        env: Some(
            [(
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", bin.display()),
            )]
            .into(),
        ),
        cwd: None,
    };
    let line = format!("manifold-test-tool > {}", mark.display());
    e.act(&cmd::command_id(&line), None, &context).unwrap();
    wait_for("the client's tool to run", || read(&mark) == "from-tool\n");
}
