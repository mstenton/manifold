//! A change is something the core can tell: an item whose value changed while
//! its id stayed is a changed list, and a row is replaced, never repeated.
//! (The review of 0.3 found that the comparison saw only ids and ranks, and
//! that the test meant to guard it offered an empty batch.)

use manifold_core::engine::{Engine, MAX_RESULTS, Snapshot, Target};
use manifold_core::model::Context;
use manifold_core::{
    Action, Adapter, Cancel, Candidate, Integrator, Item, Order, Outcome, Provider, Query,
    Registry, Sink,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Offers each batch in turn, `gap` apart, and answers `resolve` from `now`.
struct Steps {
    batches: Vec<Vec<Item>>,
    gap: Duration,
    /// What `resolve` knows (changes under test).
    known: Mutex<Vec<Item>>,
}

impl Steps {
    fn new(batches: Vec<Vec<Item>>) -> Self {
        Steps {
            batches,
            gap: Duration::from_millis(160),
            known: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for Steps {
    fn name(&self) -> &str {
        "steps"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        for (n, batch) in self.batches.iter().enumerate() {
            if n > 0 {
                std::thread::sleep(self.gap);
            }
            sink.offer(batch.iter().cloned().map(Candidate::new).collect());
        }
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        self.known
            .lock()
            .unwrap()
            .iter()
            .find(|i| i.id == id)
            .cloned()
    }
}

/// Offers `stop` while `state` is `running`.
struct Stoppable;
impl Adapter for Stoppable {
    fn name(&self) -> &str {
        "stoppable"
    }
    fn actions(&self, item: &Item) -> Vec<Action> {
        if item.properties.get("state").and_then(|v| v.as_str()) == Some("running") {
            vec![Action::new("stop", "Stop")]
        } else {
            vec![Action::new("show", "Show")]
        }
    }
}
struct Anyone;
impl Integrator for Anyone {
    fn name(&self) -> &str {
        "anyone"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(&self, _: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        Ok(Outcome::Done)
    }
}

fn thing(id: &str, label: &str) -> Item {
    Item::new(id, "things", "thing", label)
}

fn run_item(id: &str, state: &str) -> Item {
    let mut i = thing(id, "job");
    i.properties.insert("state".into(), state.into());
    i
}

fn engine(steps: Steps) -> Engine {
    Engine::new(
        Registry::new()
            .provider(Arc::new(steps))
            .unwrap()
            .adapter(Arc::new(Stoppable))
            .integrator(Arc::new(Anyone)),
    )
}

fn snapshots(e: &Engine, order: Order) -> (Vec<Snapshot>, bool) {
    let seen = Mutex::new(Vec::new());
    let out = e.query_ordered("", None, None, order, &Cancel::new(), &|s| {
        seen.lock().unwrap().push(s)
    });
    (seen.into_inner().unwrap(), out.partial)
}

fn ids(s: &Snapshot) -> Vec<&str> {
    s.items.iter().map(|i| i.id.as_str()).collect()
}

#[test]
fn a_nonempty_batch_that_falls_wholly_below_the_cut_changes_nothing_and_sends_nothing() {
    let first: Vec<Item> = (0..MAX_RESULTS)
        .map(|n| thing(&format!("a{n:05}"), "x"))
        .collect();
    let below: Vec<Item> = (0..10).map(|n| thing(&format!("z{n}"), "x")).collect();
    let (all, partial) = snapshots(&engine(Steps::new(vec![first, below])), Order::Stable);
    assert_eq!(all.len(), 1, "the list never changed after its first send");
    assert_eq!(all[0].items.len(), MAX_RESULTS);
    assert!(all[0].items.iter().all(|i| i.id.starts_with('a')));
    assert!(partial, "the cut is reported");
}

#[test]
fn a_changed_value_under_the_same_id_is_a_changed_list_and_one_row() {
    let (all, _) = snapshots(
        &engine(Steps::new(vec![
            vec![thing("one", "before")],
            vec![thing("one", "after")],
        ])),
        Order::Stable,
    );
    assert_eq!(all.len(), 2, "the second value is sent");
    assert_eq!(all[0].items[0].label, "before");
    assert_eq!(all[1].items.len(), 1, "replaced in place, not appended");
    assert_eq!(all[1].items[0].label, "after");
}

#[test]
fn a_replaced_row_is_decorated_again_and_an_unchanged_one_is_not_sent() {
    let (all, _) = snapshots(
        &engine(Steps::new(vec![
            vec![run_item("run", "running")],
            vec![run_item("run", "running")],
            vec![run_item("run", "exited")],
        ])),
        Order::Stable,
    );
    let actions =
        |s: &Snapshot| -> Vec<String> { s.items[0].actions.iter().map(|a| a.id.clone()).collect() };
    assert_eq!(
        all.len(),
        2,
        "an offer that says the same thing is not a change"
    );
    assert_eq!(actions(&all[0]), ["stop"]);
    assert_eq!(
        actions(&all[1]),
        ["show"],
        "the ended run no longer offers stop"
    );
}

#[test]
fn two_offers_of_one_id_in_one_batch_are_one_row_and_the_later_wins() {
    let (all, _) = snapshots(
        &engine(Steps::new(vec![vec![
            thing("one", "first"),
            thing("one", "second"),
        ]])),
        Order::Stable,
    );
    assert_eq!(ids(&all[0]), ["one"]);
    assert_eq!(all[0].items[0].label, "second");
}

#[test]
fn an_item_that_is_not_there_any_more_is_reported_missing_by_a_reading() {
    let steps = Steps::new(Vec::new());
    *steps.known.lock().unwrap() = vec![thing("a", "A"), thing("b", "B")];
    let known = Arc::new(steps);
    let e = Engine::new(Registry::new().provider(known.clone()).unwrap());
    let target = Target::Items(vec!["a".into(), "b".into()]);
    let first = e.read(&target, &Cancel::new());
    assert_eq!(first.items.len(), 2);
    assert!(first.missing.is_empty());
    known.known.lock().unwrap().retain(|i| i.id != "b");
    let second = e.read(&target, &Cancel::new());
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.missing, ["b"]);
}
