//! Relations: stored and queried, followed through the engine; one answerer
//! per name.

use manifold_core::engine::Engine;
use manifold_core::{
    Answer, Cancel, Candidate, Item, Provider, Query, Registry, Relation, RelationSpec, Sink,
};
use std::sync::{Arc, Mutex};

/// Makes `box:N` items, each storing `folder` -> `shelf` and declaring a
/// queried `contents`, answered by [`Answerer`].
struct Boxes;

impl Provider for Boxes {
    fn name(&self) -> &str {
        "boxes"
    }
    fn serves(&self, domain: &str) -> bool {
        domain == "boxes"
    }
    fn query(&self, _: &Query, _: &Cancel, _: &mut Sink) {}
    fn resolve(&self, id: &str) -> Option<Item> {
        let n = id.strip_prefix("box:")?;
        let mut item = Item::new(id, "boxes", "box", format!("box {n}"));
        item.relations.push(Relation::stored("shelf", "shelf:1"));
        item.relations.push(Relation::queried("sorted"));
        Some(item)
    }
    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new("shelf", "Shelf", Answer::Stored)]
    }
}

/// Resolves `shelf:1`, and answers `sorted` for any box.
struct Answerer {
    name: &'static str,
    asked: Mutex<Vec<Query>>,
}

impl Provider for Answerer {
    fn name(&self) -> &str {
        self.name
    }
    fn serves(&self, domain: &str) -> bool {
        domain == "shelves"
    }
    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        self.asked.lock().unwrap().push(q.clone());
        if q.relation.as_deref() == Some("sorted") {
            sink.offer(vec![Candidate::new(Item::new(
                "shelf:9",
                "shelves",
                "shelf",
                "sorted shelf",
            ))]);
        }
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "shelf:1").then(|| Item::new(id, "shelves", "shelf", "the shelf"))
    }
    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new("sorted", "Sorted", Answer::Provider)]
    }
}

fn engine() -> (Engine, Arc<Answerer>) {
    let answerer = Arc::new(Answerer {
        name: "shelves",
        asked: Mutex::new(Vec::new()),
    });
    let registry = Registry::new()
        .provider(Arc::new(Boxes))
        .unwrap()
        .provider(answerer.clone())
        .unwrap();
    (Engine::new(registry), answerer)
}

fn follow(e: &Engine, from: &str, relation: &str) -> (Vec<String>, Option<String>) {
    let seen = Mutex::new(Vec::new());
    let outcome = e.query_relation(
        "",
        None,
        Some(from),
        Some(relation),
        manifold_core::Order::Stable,
        false,
        &Cancel::new(),
        &|s| *seen.lock().unwrap() = s.items.iter().map(|i| i.id.clone()).collect(),
    );
    (seen.into_inner().unwrap(), outcome.error)
}

#[test]
fn a_stored_relation_leads_to_its_target_and_asks_no_provider_to_search() {
    let (e, answerer) = engine();
    let (ids, error) = follow(&e, "box:1", "shelf");
    assert_eq!((ids, error), (vec!["shelf:1".to_string()], None));
    assert!(answerer.asked.lock().unwrap().is_empty());
}

#[test]
fn a_queried_relation_goes_to_the_provider_that_answers_it_with_the_scope_and_name() {
    let (e, answerer) = engine();
    let (ids, error) = follow(&e, "box:1", "sorted");
    assert_eq!((ids, error), (vec!["shelf:9".to_string()], None));
    let asked = answerer.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].scope.as_deref(), Some("box:1"));
    assert_eq!(asked[0].relation.as_deref(), Some("sorted"));
}

#[test]
fn an_ordinary_query_never_reaches_a_provider_with_a_relation_set() {
    let (e, answerer) = engine();
    e.query("x", None, None, &Cancel::new(), &mut |_| {});
    assert!(
        answerer
            .asked
            .lock()
            .unwrap()
            .iter()
            .all(|q| q.relation.is_none())
    );
}

#[test]
fn relations_are_listed_with_label_and_kind_and_an_unknown_one_says_what_exists() {
    let (e, _) = engine();
    let listed = e.relations_of("box:1", &Cancel::new()).unwrap().unwrap();
    let got: Vec<(&str, &str, &str)> = listed
        .iter()
        .map(|r| (r.name.as_str(), r.label.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("shelf", "Shelf", "stored"),
            ("sorted", "Sorted", "queried")
        ]
    );
    assert!(e.relations_of("nobody", &Cancel::new()).unwrap().is_none());
    let (ids, error) = follow(&e, "box:1", "nope");
    assert!(ids.is_empty());
    let error = error.unwrap();
    assert!(
        error.contains("no relation 'nope'") && error.contains("shelf, sorted"),
        "{error}"
    );
}

#[test]
fn two_providers_answering_one_relation_name_is_an_error_naming_both() {
    let second = Arc::new(Answerer {
        name: "other-shelves",
        asked: Mutex::new(Vec::new()),
    });
    let (first, _) = (
        Arc::new(Answerer {
            name: "shelves",
            asked: Mutex::new(Vec::new()),
        }),
        (),
    );
    // The error comes at registration, before any query could be ambiguous.
    let registry = Registry::new().provider(first).unwrap();
    let error = registry.provider(second).err().expect("a clash");
    assert!(
        error.contains("'sorted'") && error.contains("shelves") && error.contains("other-shelves"),
        "{error}"
    );
}

#[test]
fn several_providers_may_store_the_same_relation_on_their_own_items() {
    struct Also;
    impl Provider for Also {
        fn name(&self) -> &str {
            "also"
        }
        fn query(&self, _: &Query, _: &Cancel, _: &mut Sink) {}
        fn resolve(&self, _: &str) -> Option<Item> {
            None
        }
        fn relations(&self) -> Vec<RelationSpec> {
            vec![RelationSpec::new("shelf", "Shelf", Answer::Stored)]
        }
    }
    Registry::new()
        .provider(Arc::new(Boxes))
        .unwrap()
        .provider(Arc::new(Also))
        .expect("stored on both is fine");
}
