//! Showing output, stopping and rerunning, through the real engine. Only
//! harmless commands run (echo, printf, yes|head, sleep, trap loops of sleep).

use manifold_core::engine::Engine;
use manifold_core::{Adapter, Cancel, Context, Item, Outcome, Registry};
use manifold_domains::commands::CommandsAdapter;
use manifold_plugin_shell::{Settings, Store, register, stop_captured};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct World {
    engine: Engine,
    store: Arc<Store>,
}

/// Whatever a test starts, it does not outlive it: not even when it panics.
impl Drop for World {
    fn drop(&mut self) {
        self.store.kill_all_for_tests();
    }
}

impl World {
    fn new() -> Self {
        let store = Arc::new(Store::default());
        let registry = register(
            Registry::new(),
            Settings {
                store: Some(Arc::clone(&store)),
                ..Default::default()
            },
        )
        .unwrap()
        .adapter(Arc::new(CommandsAdapter) as Arc<dyn Adapter>);
        World {
            engine: Engine::new(registry),
            store,
        }
    }

    /// Run `line` with `action`; returns the outcome.
    fn act(&self, line: &str, action: &str) -> Outcome {
        self.engine
            .act(
                &format!("command:{line}"),
                Some(action),
                &Context::default(),
            )
            .unwrap()
    }

    /// Run with `show` and return the invocation id.
    fn show(&self, line: &str) -> String {
        match self.act(line, "show") {
            Outcome::Browse(id) => id,
            other => panic!("expected to browse, got {other:?}"),
        }
    }

    /// The page of a run (waits for it to end, like a client would).
    fn page(&self, run: &str, text: &str) -> (Vec<Item>, Option<String>) {
        let mut items = Vec::new();
        let outcome = self
            .engine
            .query(text, None, Some(run), &Cancel::new(), &mut |b| {
                items.extend(b)
            });
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        (items, outcome.parent)
    }

    fn state(&self, run: &str) -> String {
        self.store.get(run).unwrap().state.to_string()
    }

    fn act_on(&self, id: &str, action: &str) -> Result<Outcome, String> {
        self.engine.act(id, Some(action), &Context::default())
    }
}

fn labels(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.label.as_str()).collect()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .contains(") Z ")
}

#[test]
fn show_returns_the_run_and_its_page_has_status_then_output_in_order_stderr_included() {
    let w = World::new();
    let run = w.show("echo one; echo two 1>&2; echo three");
    assert!(run.starts_with("run:"));
    let (items, parent) = w.page(&run, "");
    let l = labels(&items);
    assert!(l[0].starts_with("exited (0)"), "{l:?}");
    assert_eq!(&l[1..], ["one", "two", "three"], "{l:?}");
    assert!(items.iter().all(|i| i.kind == "output-line"));
    assert_eq!(
        items[0].subtitle.as_deref(),
        Some("$ echo one; echo two 1>&2; echo three")
    );
    assert_eq!(
        parent.as_deref(),
        Some("commands:prompt"),
        "back goes to the prompt"
    );
    // A failing command says so.
    let bad = w.show("echo boom; exit 3");
    let (items, _) = w.page(&bad, "");
    assert!(
        labels(&items)[0].starts_with("failed (3)"),
        "{:?}",
        labels(&items)
    );
}

#[test]
fn the_page_waits_for_the_run_to_end_and_a_cancel_stops_the_wait() {
    let w = World::new();
    let run = w.show("sleep 1; echo late");
    let start = Instant::now();
    let (items, _) = w.page(&run, "");
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "came back before it ended"
    );
    assert_eq!(labels(&items)[1..], ["late"]);

    // Waiting on a long run, a newer query (cancel) ends the wait at once.
    let slow = w.show("sleep 20");
    let cancel = Cancel::new();
    let waiting = {
        let c = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            c.cancel();
        })
    };
    let start = Instant::now();
    let mut got = Vec::new();
    w.engine
        .query("", None, Some(&slow), &cancel, &mut |b| got.extend(b));
    waiting.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(got.is_empty());
    w.act_on(&slow, "stop").unwrap();
}

#[test]
fn a_run_started_with_run_keeps_no_output_and_says_so_at_once() {
    let w = World::new();
    w.act("sleep 3", "run");
    let run = w.store.all()[0].id.clone();
    let start = Instant::now();
    let (items, _) = w.page(&run, "");
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "must not wait for a run that keeps no output"
    );
    assert_eq!(labels(&items)[0], "running", "no clock in the text");
    assert!(labels(&items)[1].starts_with("No output was kept"));
    w.act_on(&run, "stop").unwrap();
}

#[test]
fn only_the_tail_is_kept_the_page_shows_the_last_lines_and_says_what_was_dropped() {
    let w = World::new();
    // 400,000 short lines is far more than the 256 KiB kept.
    let run = w.show("yes line | head -n 400000");
    let (items, _) = w.page(&run, "");
    let l = labels(&items);
    assert!(l[0].starts_with("exited (0)"));
    assert!(
        l[1].contains("bytes of older output were dropped"),
        "{:?}",
        l[1]
    );
    assert!(l[1].contains("256 KiB"), "{:?}", l[1]);
    assert_eq!(l.len(), 2 + 2000, "status, one note, the last 2000 lines");
    assert!(l[2..].iter().all(|x| *x == "line"));
}

#[test]
fn typing_on_the_page_filters_the_lines_and_keeps_the_status() {
    let w = World::new();
    let run = w.show("printf 'apple\\nbanana\\ncherry\\napricot\\n'");
    let (items, _) = w.page(&run, "ap");
    let l = labels(&items);
    assert!(l[0].starts_with("exited"));
    assert_eq!(&l[1..], ["apple", "apricot"]);
}

#[test]
fn a_line_has_no_actions_and_still_resolves() {
    let w = World::new();
    let run = w.show("echo hi");
    let (items, _) = w.page(&run, "");
    let line = &items[1];
    assert_eq!(line.id, format!("{run}#0"));
    assert!(line.actions.is_empty());
    let err = w
        .engine
        .act(&line.id, None, &Context::default())
        .unwrap_err();
    assert!(err.contains("no actions"), "{err}");
}

#[test]
fn an_invocations_default_is_to_show_its_page() {
    let w = World::new();
    let run = w.show("echo x");
    wait_for("it to end", || w.state(&run) == "exited");
    let outcome = w.engine.act(&run, None, &Context::default()).unwrap();
    assert_eq!(outcome, Outcome::Browse(run.clone()));
}

#[test]
fn stop_ends_the_whole_process_group_and_marks_the_run_stopped() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    // A shell that starts a background sleep and waits: two processes.
    let run = w.show(&format!("sleep 30 & echo $! > {}; wait", pidfile.display()));
    wait_for("the child to start", || {
        std::fs::read_to_string(&pidfile).is_ok_and(|p| !p.trim().is_empty())
    });
    let child: i64 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(child));

    // While running: stop and show are offered, rerun is not.
    let item = w
        .engine
        .query("", Some("commands"), None, &Cancel::new(), &mut |_| {});
    assert!(item.error.is_none());
    let ids = |state_running: bool| -> Vec<String> {
        let mut found = Vec::new();
        w.engine
            .query("", Some("commands"), None, &Cancel::new(), &mut |b| {
                found.extend(b)
            });
        let item = found.into_iter().find(|i| i.id == run).unwrap();
        assert_eq!(item.properties["state"] == "running", state_running);
        item.actions.into_iter().map(|a| a.id).collect()
    };
    assert_eq!(ids(true), ["show", "stop"]);

    w.act_on(&run, "stop").unwrap();
    wait_for("the run to be stopped", || w.state(&run) == "stopped");
    wait_for("the child to die", || !alive(child));
    assert_eq!(ids(false), ["show", "rerun"]);
    // The page says stopped.
    assert!(labels(&w.page(&run, "").0)[0].starts_with("stopped"));
    // Stopping again is refused with a message, and stop is no longer offered.
    assert!(w.act_on(&run, "stop").is_err());
}

#[test]
fn a_run_that_ignores_sigterm_is_killed_after_the_grace_period() {
    let w = World::new();
    // TERM is ignored by the shell and (inherited) by its sleeps.
    let run = w.show("trap '' TERM; while :; do sleep 0.2; done");
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    w.act_on(&run, "stop").unwrap();
    wait_for("the run to be killed", || w.state(&run) == "stopped");
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(2),
        "killed too early ({took:?}): TERM was ignored"
    );
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[test]
fn rerun_starts_a_new_invocation_the_same_way_and_only_once_ended() {
    let w = World::new();
    let first = w.show("echo again");
    wait_for("it to end", || w.state(&first) == "exited");
    let outcome = w.act_on(&first, "rerun").unwrap();
    let Outcome::Browse(second) = outcome else {
        panic!("a rerun of a show run browses the new run");
    };
    assert_ne!(first, second);
    assert_eq!(labels(&w.page(&second, "").0)[1..], ["again"]);

    // A run started with `run` reruns as `run`: nothing to browse.
    w.act("true", "run");
    let plain = w.store.all()[0].id.clone();
    wait_for("it to end", || w.state(&plain) == "exited");
    assert_eq!(w.act_on(&plain, "rerun").unwrap(), Outcome::Done);

    // Not while it runs.
    let running = w.show("sleep 20");
    assert!(w.act_on(&running, "rerun").is_err());
    w.act_on(&running, "stop").unwrap();
}

#[test]
fn when_the_daemon_exits_runs_that_show_output_are_stopped_and_plain_runs_are_left_alone() {
    let w = World::new();
    let shown = w.show("sleep 30");
    w.act("sleep 30", "run");
    let plain = w.store.all().into_iter().find(|r| !r.captured).unwrap().id;
    stop_captured(&w.store);
    assert_eq!(w.state(&shown), "stopped");
    assert_eq!(
        w.state(&plain),
        "running",
        "a run with no pipe outlives the daemon"
    );
    w.act_on(&plain, "stop").unwrap();
}

/// A run whose shell leaves on SIGTERM but whose child ignores it (the child
/// writes its pid to `pidfile`). Returns the run id and the child's pid.
fn run_with_a_stubborn_child(w: &World, pidfile: &std::path::Path) -> (String, i64) {
    // The child writes its own pid *after* it ignores SIGTERM, so a stop that
    // comes as soon as the file exists cannot beat the trap (a race the pid
    // written by the parent right after the fork lost under load). `exec`
    // keeps the pid, and an ignored signal stays ignored across it.
    let run = w.show(&format!(
        "sh -c 'trap \"\" TERM; echo $$ > {}; exec sleep 30' & wait",
        pidfile.display()
    ));
    wait_for("the child to start", || {
        std::fs::read_to_string(pidfile).is_ok_and(|p| !p.trim().is_empty())
    });
    let child: i64 = std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(child));
    (run, child)
}

#[test]
fn a_child_that_ignores_sigterm_is_killed_even_though_the_leader_has_gone() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let (run, child) = run_with_a_stubborn_child(&w, &dir.path().join("child.pid"));
    let start = Instant::now();
    w.act_on(&run, "stop").unwrap();
    // The leader leaves at once; the child is still there until the grace ends.
    wait_for("the shell to be stopped", || w.state(&run) == "stopped");
    assert!(alive(child), "it ignores SIGTERM, so it is still running");
    wait_for("the child to be killed", || !alive(child));
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(2),
        "killed too early ({took:?})"
    );
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[test]
fn the_same_when_the_daemon_exits() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let (_run, child) = run_with_a_stubborn_child(&w, &dir.path().join("child.pid"));
    stop_captured(&w.store);
    wait_for("the child to be killed", || !alive(child));
}

/// `sleep 30 &` keeps the output pipe open after the shell has gone. Returns
/// the run id and that child's pid, once the shell has ended and the child
/// still holds the pipe.
fn run_whose_shell_ended_but_whose_child_holds_the_pipe(
    w: &World,
    pidfile: &std::path::Path,
) -> (String, i64) {
    let run = w.show(&format!(
        "sleep 30 & echo $! > {}; echo done",
        pidfile.display()
    ));
    wait_for("the shell to end", || w.state(&run) == "exited");
    let child: i64 = std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(child));
    (run, child)
}

#[test]
fn a_run_is_owned_until_its_pipe_closes_and_stop_can_still_reach_it() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let (run, child) =
        run_whose_shell_ended_but_whose_child_holds_the_pipe(&w, &dir.path().join("c.pid"));
    // History says ended; ownership says the group is still ours.
    let held = w.store.get(&run).unwrap();
    assert!(held.ended.is_some() && held.holds_output);
    assert_eq!(w.store.owned_captured(), std::slice::from_ref(&run));
    // The item says so and offers `stop` (and still `rerun`).
    let item = w.engine.item(&run).unwrap().unwrap();
    assert_eq!(item.properties["holds_output"], true);
    let actions: Vec<_> = item.actions.iter().map(|a| a.id.as_str()).collect();
    assert!(
        actions.contains(&"stop") && actions.contains(&"rerun"),
        "{actions:?}"
    );
    // Stopping it ends the child, and the history still says "exited".
    w.act_on(&run, "stop").unwrap();
    wait_for("the child to be killed", || !alive(child));
    wait_for("the pipe to close", || w.store.owned_captured().is_empty());
    assert_eq!(w.state(&run), "exited");
    let after = w.engine.item(&run).unwrap().unwrap();
    assert!(!after.properties.contains_key("holds_output"));
    assert!(after.actions.iter().all(|a| a.id != "stop"));
    assert!(w.act_on(&run, "stop").is_err(), "nothing left to stop");
}

/// Ends the process on drop, so a failing test leaves nothing running.
struct KillOnDrop(i64);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = manifold_core::signal::kill_process(self.0, libc::SIGKILL);
    }
}

#[test]
fn an_ended_run_whose_group_is_empty_has_nothing_to_stop_and_nothing_is_signalled() {
    // The shell ends, and what holds the pipe left the group (its own
    // session). The run still "holds output" and offers `stop`, but the group
    // the run led has no member: its number must not be signalled, because by
    // now it could belong to anyone.
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("c.pid");
    let run = w.show(&format!(
        "setsid sleep 30 & echo $! > {}; echo done",
        pidfile.display()
    ));
    wait_for("the shell to end", || w.state(&run) == "exited");
    let child: i64 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _guard = KillOnDrop(child);
    wait_for("the child to hold the pipe", || {
        w.store.owned_captured() == [run.clone()]
    });
    let error = w.act_on(&run, "stop").unwrap_err();
    assert!(error.contains("nothing is left to stop"), "{error}");
    assert!(
        alive(child),
        "it was never in the group, and was not signalled"
    );
    assert!(w.store.problems().is_empty(), "{:?}", w.store.problems());
}

#[test]
fn shutdown_kills_what_a_finished_shell_left_holding_the_pipe() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let (run, child) =
        run_whose_shell_ended_but_whose_child_holds_the_pipe(&w, &dir.path().join("c.pid"));
    let problems = stop_captured(&w.store);
    assert!(problems.is_empty(), "{problems:?}");
    wait_for("the child to be killed", || !alive(child));
    assert!(w.store.owned_captured().is_empty());
    assert_eq!(w.state(&run), "exited");
}

#[test]
fn a_run_that_holds_its_pipe_is_not_forgotten_to_make_room() {
    let w = World::new();
    let dir = tempfile::tempdir().unwrap();
    let (run, child) =
        run_whose_shell_ended_but_whose_child_holds_the_pipe(&w, &dir.path().join("c.pid"));
    for n in 0..60 {
        w.act(&format!("echo filler{n}"), "run");
    }
    wait_for("the fillers to end", || w.store.counts().0 == 0);
    assert!(w.store.get(&run).is_some(), "its group is still owned");
    assert!(alive(child));
}

#[test]
fn what_could_not_be_waited_for_or_signalled_is_reported_by_doctor() {
    let w = World::new();
    assert!(w.engine.doctor().iter().all(|c| c.name != "shell runs"));
    // Never a real group: the guard kills every run's group on drop, and a pid
    // of 1 would be `kill(-1)`, which signals everything the user owns.
    let id = w.store.start("echo x", "run", FAKE_PID, None);
    w.store.finish_unknown(&id, "no child processes");
    w.store
        .note_problem("could not signal process group 9: Operation not permitted".into());
    let run = w.store.get(&id).unwrap();
    assert_eq!(
        (run.state, run.ended.is_some()),
        ("failed", true),
        "ended, outcome unknown"
    );
    let checks = w.engine.doctor();
    let check = checks
        .iter()
        .find(|c| c.name == "shell runs")
        .expect("a doctor line");
    assert_eq!(check.state, manifold_core::protocol::CheckState::Degraded);
    assert!(
        check.detail.contains("2 problem(s)") && check.detail.contains("Operation not permitted"),
        "{}",
        check.detail
    );
}

/// A pid no process has (above any `pid_max`), safe to signal as a group.
const FAKE_PID: u32 = 2_000_000_000;
