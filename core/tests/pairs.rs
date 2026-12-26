//! Actions on a pair: the second item comes from a relation, and the core
//! checks it is one the relation gives.

use manifold_core::engine::Engine;
use manifold_core::{
    Action, Adapter, Answer, Cancel, Candidate, Context, Integrator, Item, Outcome, Provider,
    Query, Registry, Relation, RelationSpec, Sink,
};
use std::sync::{Arc, Mutex};

/// Documents (`doc:N`) with a queried relation `readers`; readers (`app:a`,
/// `app:b`) answer it, but only `app:a` for `doc:1`.
struct World;

impl Provider for World {
    fn name(&self) -> &str {
        "world"
    }
    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        if q.relation.as_deref() == Some("readers") {
            let doc = q.origin.as_ref().map(|i| i.id.as_str());
            let mut out = vec![Candidate::new(reader("app:a"))];
            if doc != Some("doc:1") {
                out.push(Candidate::new(reader("app:b")));
            }
            sink.offer(out);
        }
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        if id.starts_with("app:") {
            return Some(reader(id));
        }
        id.starts_with("doc:").then(|| {
            let mut item = Item::new(id, "docs", "doc", id);
            item.relations.push(Relation::queried("readers"));
            item
        })
    }
    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new("readers", "Readers", Answer::Provider)]
    }
}

fn reader(id: &str) -> Item {
    Item::new(id, "readers", "reader", id)
}

struct Offers {
    relation: &'static str,
}

impl Adapter for Offers {
    fn name(&self) -> &str {
        "offers"
    }
    fn actions(&self, item: &Item) -> Vec<Action> {
        if item.domain != "docs" {
            return Vec::new();
        }
        vec![
            Action::new("read", "Read").as_default(),
            Action::new("read-with", "Read with…").with_relation(self.relation),
        ]
    }
}

#[derive(Default)]
struct Runs {
    seen: Mutex<Vec<String>>,
}

impl Integrator for Runs {
    fn name(&self) -> &str {
        "runs"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(&self, item: &Item, action: &Action, _: &Context) -> Result<Outcome, String> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{} {}", action.id, item.id));
        Ok(Outcome::Done)
    }
    fn run_with(
        &self,
        item: &Item,
        action: &Action,
        with: &Item,
        _: &Context,
    ) -> Result<Outcome, String> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{} {} with {}", action.id, item.id, with.id));
        Ok(Outcome::Done)
    }
}

fn engine(relation: &'static str) -> (Engine, Arc<Runs>) {
    let runs = Arc::new(Runs::default());
    let registry = Registry::new()
        .provider(Arc::new(World))
        .unwrap()
        .adapter(Arc::new(Offers { relation }))
        .integrator(runs.clone());
    (Engine::new(registry), runs)
}

fn act(e: &Engine, id: &str, action: &str, with: Option<&str>) -> Result<Outcome, String> {
    e.act_with(id, Some(action), with, &Context::default())
}

#[test]
fn an_action_on_a_pair_runs_with_both_items_when_the_second_is_one_the_relation_gives() {
    let (e, runs) = engine("readers");
    act(&e, "doc:2", "read-with", Some("app:b")).unwrap();
    act(&e, "doc:2", "read", None).unwrap();
    assert_eq!(
        *runs.seen.lock().unwrap(),
        ["read-with doc:2 with app:b", "read doc:2"]
    );
}

#[test]
fn a_second_item_the_relation_does_not_give_is_refused_and_nothing_runs() {
    let (e, runs) = engine("readers");
    // app:b exists, but does not read doc:1.
    let err = act(&e, "doc:1", "read-with", Some("app:b")).unwrap_err();
    assert!(
        err.contains("'app:b' is not one of what 'readers' gives for doc:1"),
        "{err}"
    );
    // An item that is not in the relation at all.
    let err = act(&e, "doc:2", "read-with", Some("doc:2")).unwrap_err();
    assert!(err.contains("is not one of what 'readers' gives"), "{err}");
    assert!(runs.seen.lock().unwrap().is_empty());
}

#[test]
fn a_missing_second_item_says_which_relation_and_how_to_list_the_choices_and_a_plain_action_takes_none()
 {
    let (e, _) = engine("readers");
    let err = act(&e, "doc:2", "read-with", None).unwrap_err();
    assert!(
        err.contains("needs a second item from the relation 'readers'")
            && err.contains("manifold related doc:2 readers"),
        "{err}"
    );
    let err = act(&e, "doc:2", "read", Some("app:a")).unwrap_err();
    assert!(err.contains("takes no second item"), "{err}");
}

#[test]
fn an_action_naming_a_relation_nobody_answers_is_an_error_for_the_item() {
    let (e, _) = engine("nonesuch");
    let err = e.item("doc:2").unwrap_err();
    assert!(
        err.contains("'nonesuch'") && err.contains("nothing declares"),
        "{err}"
    );
    // And it is not offered a half-working action: the item has none.
    let mut rows = Vec::new();
    e.query("doc", None, None, &Cancel::new(), &mut |r| rows = r);
    assert!(rows.iter().all(|i| i.actions.is_empty()));
}
