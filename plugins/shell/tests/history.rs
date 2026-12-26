//! Command history through the real engine: what is remembered, in what
//! order it is offered, and what is never written down.

use manifold_core::engine::Engine;
use manifold_core::{Adapter, Cancel, Context, Item, Registry, Usage};
use manifold_domains::commands::CommandsAdapter;
use manifold_plugin_shell::{Settings, Store, register};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The engine and a guard that kills runs still going when the test ends,
/// by panic too.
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

fn engine(history: &Path, usage: Arc<Usage>) -> (Rig, Arc<Store>) {
    let store = Arc::new(Store::persistent(history.to_path_buf()));
    let registry = register(
        Registry::new().usage(usage),
        Settings {
            store: Some(Arc::clone(&store)),
            ..Default::default()
        },
    )
    .unwrap()
    .adapter(Arc::new(CommandsAdapter) as Arc<dyn Adapter>);
    let rig = Rig {
        engine: Engine::new(registry),
        store: Arc::clone(&store),
    };
    (rig, store)
}

fn prompt(engine: &Engine, text: &str) -> Vec<Item> {
    let mut items = Vec::new();
    engine.query(&format!(">{text}"), None, None, &Cancel::new(), &mut |b| {
        items.extend(b)
    });
    items
}

fn rows(items: &[Item]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|i| (i.kind.clone(), i.label.clone()))
        .collect()
}

fn run(engine: &Engine, store: &Store, line: &str) {
    engine
        .act(&format!("command:{line}"), None, &Context::default())
        .unwrap();
    // Wait for it to end so the next listing is stable.
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.counts_running() > 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_run_is_remembered_in_the_state_file_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state/commands.json");
    let (e, store) = engine(&file, Arc::new(Usage::in_memory()));
    run(&e, &store, "echo one");
    run(&e, &store, "echo two");
    assert!(file.exists());

    // A new daemon on the same file offers them (no invocations yet).
    let (e2, _) = engine(&file, Arc::new(Usage::in_memory()));
    let items = prompt(&e2, "");
    assert_eq!(
        rows(&items),
        [
            ("command".into(), "echo two".into()),
            ("command".into(), "echo one".into())
        ]
    );
    // When it ran is a number, not text ("3 min ago" is the client's to write).
    assert!(items[0].subtitle.is_none());
    assert!(items[0].properties["last"].as_u64().unwrap() > 1_000_000_000);
    // Each is a command item: it can be run again from here.
    assert_eq!(items[0].actions[0].id, "run");
}

#[test]
fn a_line_that_starts_with_a_space_runs_but_is_never_written_down() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("commands.json");
    let marker = dir.path().join("marker");
    let (e, store) = engine(&file, Arc::new(Usage::in_memory()));
    let secret = format!(" touch {}", marker.display());
    run(&e, &store, &secret);
    assert!(marker.exists(), "it still ran");
    run(&e, &store, "echo visible");
    let on_disk = std::fs::read_to_string(&file).unwrap();
    assert!(on_disk.contains("echo visible"));
    assert!(
        !on_disk.contains("touch"),
        "the secret line was written: {on_disk}"
    );
    assert!(
        !prompt(&e, "")
            .iter()
            .any(|i| i.label.contains("touch") && i.kind == "command")
    );
}

#[test]
fn the_bare_prompt_lists_what_runs_then_what_you_ran_and_hides_ended_runs_until_searched() {
    let dir = tempfile::tempdir().unwrap();
    let (e, store) = engine(&dir.path().join("c.json"), Arc::new(Usage::in_memory()));
    run(&e, &store, "echo done");
    e.act("command:sleep 5", None, &Context::default()).unwrap();

    let bare = rows(&prompt(&e, ""));
    assert_eq!(
        bare,
        [
            ("invocation".into(), "sleep 5".into()),
            ("command".into(), "sleep 5".into()),
            ("command".into(), "echo done".into()),
        ],
        "running first, then history; the ended run is not listed"
    );
    // Searching finds the ended run too, after what you typed.
    let found = rows(&prompt(&e, "echo"));
    assert_eq!(
        found[0],
        ("command".into(), "echo".into()),
        "what you typed leads"
    );
    assert!(found.contains(&("command".into(), "echo done".into())));
    assert!(found.contains(&("invocation".into(), "echo done".into())));
    // What you typed is not listed twice when it is also remembered.
    let same = rows(&prompt(&e, "echo done"));
    assert_eq!(
        same.iter()
            .filter(|r| **r == ("command".into(), "echo done".into()))
            .count(),
        1
    );
    // list commands is scoped to the domain, so the layout applies: running,
    // then remembered commands, then ended runs.
    let mut listed = Vec::new();
    e.query("", Some("commands"), None, &Cancel::new(), &mut |b| {
        listed.extend(b)
    });
    let kinds: Vec<_> = listed.iter().map(|i| i.kind.as_str()).collect();
    assert_eq!(kinds, ["invocation", "command", "command", "invocation"]);
}

#[test]
fn the_ones_you_use_most_come_first_whatever_ran_last() {
    let dir = tempfile::tempdir().unwrap();
    let (e, store) = engine(&dir.path().join("c.json"), Arc::new(Usage::in_memory()));
    for line in ["echo a", "echo a", "echo a", "echo b"] {
        run(&e, &store, line);
    }
    let labels: Vec<_> = prompt(&e, "").into_iter().map(|i| i.label).collect();
    assert_eq!(
        labels,
        ["echo a", "echo b"],
        "used three times beats used once and last"
    );
}

#[test]
fn an_unreadable_history_file_starts_empty_and_doctor_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.json");
    std::fs::write(&file, "{ nope").unwrap();
    let (e, _) = engine(&file, Arc::new(Usage::in_memory()));
    assert!(prompt(&e, "").is_empty());
    let check = e
        .doctor()
        .into_iter()
        .find(|c| c.name == "command history")
        .unwrap();
    assert!(check.detail.contains("unreadable"), "{}", check.detail);
}

#[test]
fn showing_a_command_is_a_use_of_it_but_an_invocations_own_actions_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let usage = Arc::new(Usage::in_memory());
    let (e, store) = engine(&dir.path().join("c.json"), Arc::clone(&usage));
    // Run and show: the command is used even though the outcome is Browse.
    let outcome = e
        .act("command:sleep 5", Some("show"), &Context::default())
        .unwrap();
    let manifold_core::Outcome::Browse(run_id) = outcome else {
        panic!("show browses the run");
    };
    assert!(usage.frecency("command:sleep 5") > 0.9);
    let used = usage.entries();
    // None of the invocation's own actions is a use of it (its id is transient).
    e.act(&run_id, Some("show"), &Context::default()).unwrap();
    e.act(&run_id, Some("stop"), &Context::default()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.counts_running() > 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    e.act(&run_id, Some("rerun"), &Context::default()).unwrap();
    assert_eq!(usage.entries(), used, "no entry was added for the run");
    assert_eq!(usage.frecency(&run_id), 0.0);
}

#[test]
fn the_history_file_is_private_and_an_old_readable_one_is_tightened_on_load() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("commands.json");
    // An older version left it readable by everyone.
    std::fs::write(&file, r#"{"commands":[{"line":"echo old","last":1}]}"#).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (e, store) = engine(&file, Arc::new(Usage::in_memory()));
    assert_eq!(mode(&file), 0o600, "tightened as it was loaded");
    run(&e, &store, "echo new");
    assert_eq!(mode(&file), 0o600, "and written back private");
}
