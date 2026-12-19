//! A run's state is live: watching a run (or the list of runs) through the
//! real engine and the watch hub reports it changing, with no polling by the
//! watcher. Only harmless commands run.

use manifold_core::engine::{Engine, Target, WatchQuery};
use manifold_core::watch::{Event, Hub, Update};
use manifold_core::{Adapter, Context, Order, Outcome, Registry};
use manifold_domains::commands::CommandsAdapter;
use manifold_plugin_shell::{Settings, Store, register};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

struct World {
    hub: Hub,
    engine: Arc<Engine>,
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
        let engine = Arc::new(Engine::new(registry));
        let shared = Arc::clone(&engine);
        let hub = Hub::new(move || Arc::clone(&shared));
        hub.attach(&engine);
        World { hub, engine, store }
    }

    fn start(&self, line: &str, action: &str) -> String {
        let outcome = self
            .engine
            .act(
                &format!("command:{line}"),
                Some(action),
                &Context::default(),
            )
            .unwrap();
        let _ = outcome;
        self.store.all()[0].id.clone()
    }

    fn watch(&self, target: Target) -> (manifold_core::watch::WatchHandle, Receiver<Event>) {
        let (tx, rx) = channel();
        let h = self
            .hub
            .watch(target, Duration::from_millis(100), move |e| {
                tx.send(e).is_ok()
            })
            .unwrap();
        (h, rx)
    }
}

fn next(rx: &Receiver<Event>, secs: u64) -> Option<Update> {
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(Event::Update(u)) => Some(u),
        Ok(Event::Failed(e)) => panic!("failed: {e}"),
        Err(_) => None,
    }
}

fn prop<'a>(u: &'a Update, name: &str) -> Option<&'a serde_json::Value> {
    u.changed[0].item.properties.get(name)
}

fn actions(u: &Update) -> Vec<&str> {
    u.changed[0]
        .item
        .actions
        .iter()
        .map(|a| a.id.as_str())
        .collect()
}

#[test]
fn watching_a_run_reports_it_running_then_ended_with_its_exit_status() {
    let w = World::new();
    let run = w.start("sleep 0.5; exit 3", "run");
    let (_h, rx) = w.watch(Target::Items(vec![run.clone()]));
    let first = next(&rx, 2).unwrap();
    assert_eq!(first.seq, 1);
    assert_eq!(prop(&first, "state").unwrap(), "running");
    assert_eq!(first.changed[0].item.detail.as_deref(), Some("running"));
    assert!(actions(&first).contains(&"stop"), "{:?}", actions(&first));
    assert!(prop(&first, "exit_code").is_none());

    let ended = next(&rx, 5).expect("the end is reported without anyone asking");
    assert_eq!(ended.seq, 2);
    assert_eq!(prop(&ended, "state").unwrap(), "failed");
    assert_eq!(prop(&ended, "exit_code").unwrap(), 3);
    assert!(
        !actions(&ended).contains(&"stop"),
        "an ended run cannot be stopped: {:?}",
        actions(&ended)
    );
    assert!(next(&rx, 1).is_none(), "and then nothing, it is over");
}

#[test]
fn a_stop_is_reported_as_stopped() {
    let w = World::new();
    let run = w.start("sleep 30", "run");
    let (_h, rx) = w.watch(Target::Items(vec![run.clone()]));
    next(&rx, 2).unwrap();
    w.engine
        .act(&run, Some("stop"), &Context::default())
        .unwrap();
    let u = next(&rx, 8).unwrap();
    assert_eq!(prop(&u, "state").unwrap(), "stopped");
}

#[test]
fn a_watched_list_of_runs_sees_a_run_start_and_end() {
    let w = World::new();
    let list = Target::Query(WatchQuery {
        text: String::new(),
        domain: Some("commands".into()),
        scope: None,
        order: Order::Stable,
        literal: false,
    });
    let (_h, rx) = w.watch(list);
    let first = next(&rx, 2).unwrap();
    assert!(first.changed.iter().all(|c| c.item.kind != "invocation"));
    let run = w.start("sleep 0.4", "run");
    let started = next(&rx, 3).unwrap();
    assert!(
        started
            .changed
            .iter()
            .any(|c| c.item.id == run && c.item.properties["state"] == "running")
    );
    let ended = next(&rx, 5).unwrap();
    let c = ended.changed.iter().find(|c| c.item.id == run).unwrap();
    assert_eq!(c.item.properties["state"], "exited");
    assert!(ended.order.is_some(), "it moved from running to ended");
}

#[test]
fn a_run_that_lets_go_of_its_output_pipe_is_reported_when_it_does() {
    let w = World::new();
    // The shell ends at once; a background child keeps the pipe open for a while.
    let outcome = w
        .engine
        .act(
            "command:echo hi; sleep 1 & exit 0",
            Some("show"),
            &Context::default(),
        )
        .unwrap();
    let Outcome::Browse(run) = outcome else {
        panic!("{outcome:?}")
    };
    let (_h, rx) = w.watch(Target::Items(vec![run]));
    let mut last = next(&rx, 2).unwrap();
    while let Some(u) = next(&rx, 4) {
        last = u;
    }
    assert!(
        prop(&last, "holds_output").is_none(),
        "{:?}",
        last.changed[0].item.properties
    );
    assert_eq!(prop(&last, "state").unwrap(), "exited");
}
