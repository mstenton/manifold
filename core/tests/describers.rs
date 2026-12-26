//! Describers add properties and relations from what an item is, on every
//! path by which an item leaves the core, and never clash silently.

use manifold_core::engine::{Engine, Target, WatchQuery};
use manifold_core::{
    Action, Adapter, Answer, Cancel, Candidate, Described, Describer, Item, Order, Provider, Query,
    Registry, Relation, RelationSpec, Sink, Usage,
};
use serde_json::json;
use std::sync::Arc;

/// Items `n:1` and `n:2` in the `things` domain. A search finds `n:1`; `n:2`
/// is only known by id and by `rescue`, as a used item beyond a shortlist.
struct Things;

impl Provider for Things {
    fn name(&self) -> &str {
        "things"
    }
    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        if q.scope.is_none() {
            sink.offer(vec![Candidate::new(make("n:1"))]);
        }
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        id.starts_with("n:").then(|| make(id))
    }
    fn rescue(&self, id: &str) -> Option<Candidate> {
        (id == "n:2").then(|| Candidate::new(make(id)))
    }
    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new("sibling", "Sibling", Answer::Stored)]
    }
}

fn make(id: &str) -> Item {
    let mut item = Item::new(id, "things", "thing", format!("thing {id}"));
    item.properties.insert("size".into(), json!(3));
    item.relations.push(Relation::stored("sibling", "n:1"));
    item
}

/// Adds `big` from the provider's `size`, and a queried relation.
struct Sizes;

impl Describer for Sizes {
    fn name(&self) -> &str {
        "sizes"
    }
    fn listed(&self, item: &Item) -> Described {
        if item.domain != "things" {
            return Described::default();
        }
        let size = item.properties["size"].as_u64().unwrap_or(0);
        Described::default().property("big", size > 2)
    }
}

/// A second describer that wants to claim whatever `claims` names.
struct Claims {
    name: &'static str,
    what: fn() -> Described,
}

impl Describer for Claims {
    fn name(&self) -> &str {
        self.name
    }
    fn listed(&self, _: &Item) -> Described {
        (self.what)()
    }
}

/// Sees every property of the item it is given and reports them, to prove it
/// is not shown what another describer added.
struct Sees;

impl Describer for Sees {
    fn name(&self) -> &str {
        "sees"
    }
    fn listed(&self, item: &Item) -> Described {
        let mut keys: Vec<&String> = item.properties.keys().collect();
        keys.sort();
        Described::default().property("saw", json!(keys))
    }
}

/// An adapter that offers an action only to big things: it reads what the
/// describer added, which is why describers run first.
struct BigOnly;

impl Adapter for BigOnly {
    fn name(&self) -> &str {
        "big-only"
    }
    fn actions(&self, item: &Item) -> Vec<Action> {
        if item.properties.get("big") == Some(&json!(true)) {
            vec![Action::new("lift", "Lift").as_default()]
        } else {
            Vec::new()
        }
    }
}

struct Runs;
impl manifold_core::Integrator for Runs {
    fn name(&self) -> &str {
        "runs"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(
        &self,
        _: &Item,
        _: &Action,
        _: &manifold_core::Context,
    ) -> Result<manifold_core::Outcome, String> {
        Ok(manifold_core::Outcome::Done)
    }
}

fn engine_with(describers: Vec<Arc<dyn Describer>>, usage: Arc<Usage>) -> Engine {
    let mut registry = Registry::new()
        .provider(Arc::new(Things))
        .unwrap()
        .usage(usage)
        .adapter(Arc::new(BigOnly))
        .integrator(Arc::new(Runs));
    for d in describers {
        registry = registry.describer(d).unwrap();
    }
    Engine::new(registry)
}

fn engine() -> Engine {
    engine_with(vec![Arc::new(Sizes)], Arc::new(Usage::in_memory()))
}

fn big(item: &Item) -> Option<&serde_json::Value> {
    item.properties.get("big")
}

#[test]
fn every_path_an_item_leaves_the_core_by_shows_the_same_described_properties() {
    let usage = Arc::new(Usage::in_memory());
    usage.record("n:2");
    let e = engine_with(vec![Arc::new(Sizes)], usage);
    let want = Some(&json!(true));

    // A query row.
    let mut rows = Vec::new();
    e.query("thing", None, None, &Cancel::new(), &mut |r| rows = r);
    assert!(rows.iter().any(|i| i.id == "n:1"), "{rows:?}");
    assert!(rows.iter().all(|i| big(i) == want), "query rows");

    // The usage rescue: a used item the provider's shortlist left out.
    let ranked = std::sync::Mutex::new(Vec::new());
    e.query_ranked("thing", None, None, &Cancel::new(), &|s| {
        *ranked.lock().unwrap() = s.items
    });
    let ranked = ranked.into_inner().unwrap();
    let rescued = ranked.iter().find(|i| i.id == "n:2").expect("rescued");
    assert_eq!(big(rescued), want, "rescued");

    // `item`.
    let one = e.item("n:2").unwrap().unwrap();
    assert_eq!(big(&one), want, "item");

    // A stored relation followed (`related`).
    let followed = std::sync::Mutex::new(Vec::new());
    e.query_relation(
        "",
        None,
        Some("n:2"),
        Some("sibling"),
        Order::Stable,
        false,
        &Cancel::new(),
        &|s| *followed.lock().unwrap() = s.items,
    );
    let followed = followed.into_inner().unwrap();
    assert_eq!(followed[0].id, "n:1");
    assert_eq!(big(&followed[0]), want, "related");

    // A watch: of ids, and of a query.
    let by_id = e.read(&Target::Items(vec!["n:2".into()]), &Cancel::new());
    assert_eq!(big(&by_id.items[0]), want, "watch of an item");
    let by_query = e.read(
        &Target::Query(WatchQuery {
            text: "thing".into(),
            domain: None,
            scope: None,
            relation: None,
            order: Order::Stable,
            literal: false,
        }),
        &Cancel::new(),
    );
    assert_eq!(big(&by_query.items[0]), want, "watch of a query");

    // Acting resolves it the same way: the adapter that needs `big` offers
    // its action, so describers ran before adapters.
    assert!(
        e.act("n:2", Some("lift"), &manifold_core::Context::default())
            .is_ok()
    );
    assert_eq!(
        one.actions
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["lift"]
    );
}

#[test]
fn a_describer_sees_only_what_the_provider_made() {
    let e = engine_with(
        vec![Arc::new(Sizes), Arc::new(Sees)],
        Arc::new(Usage::in_memory()),
    );
    let item = e.item("n:1").unwrap().unwrap();
    assert_eq!(item.properties["saw"], json!(["size"]), "not 'big'");
    assert_eq!(item.properties["big"], json!(true));
}

fn clash(second: Claims) -> String {
    let e = engine_with(
        vec![Arc::new(Sizes), Arc::new(second)],
        Arc::new(Usage::in_memory()),
    );
    let err = e.item("n:1").expect_err("a clash is an error");
    // Nothing is added to a row whose describers clash, and doctor says why.
    let mut rows = Vec::new();
    e.query("thing", None, None, &Cancel::new(), &mut |r| rows = r);
    let row = rows.iter().find(|i| i.id == "n:1").unwrap();
    assert!(row.properties.get("big").is_none(), "{row:?}");
    assert!(row.actions.is_empty());
    let doctor = e.doctor();
    assert!(
        doctor
            .iter()
            .any(|c| c.detail.contains(&err) || err.contains("one author")),
        "{doctor:?}"
    );
    err
}

#[test]
fn two_describers_claiming_one_property_is_an_error_naming_both() {
    let err = clash(Claims {
        name: "also-big",
        what: || Described::default().property("big", false),
    });
    assert!(
        err.contains("'big'") && err.contains("sizes") && err.contains("also-big"),
        "{err}"
    );
}

#[test]
fn a_describer_claiming_what_the_provider_set_is_an_error() {
    let err = clash(Claims {
        name: "greedy",
        what: || Described::default().property("size", 9),
    });
    assert!(
        err.contains("'size'") && err.contains("the provider") && err.contains("greedy"),
        "{err}"
    );
}

#[test]
fn the_icon_and_a_relation_name_have_one_author_too() {
    let e = engine_with(
        vec![
            Arc::new(Claims {
                name: "icon-b",
                what: || Described {
                    icon: Some("b".into()),
                    ..Default::default()
                },
            }),
            Arc::new(Claims {
                name: "icon-a",
                what: || Described {
                    icon: Some("a".into()),
                    ..Default::default()
                },
            }),
        ],
        Arc::new(Usage::in_memory()),
    );
    let err = e.item("n:1").expect_err("icon clash");
    assert!(
        err.contains("icon") && err.contains("icon-a") && err.contains("icon-b"),
        "{err}"
    );

    let e = engine_with(
        vec![Arc::new(Claims {
            name: "rel",
            what: || Described {
                relations: vec![Relation::queried("sibling")],
                ..Default::default()
            },
        })],
        Arc::new(Usage::in_memory()),
    );
    let err = e.item("n:1").expect_err("relation clash");
    assert!(
        err.contains("relation 'sibling'") && err.contains("the provider") && err.contains("rel"),
        "{err}"
    );
}

#[test]
fn a_describer_that_adds_nothing_changes_nothing() {
    let e = engine_with(
        vec![Arc::new(Claims {
            name: "quiet",
            what: Described::default,
        })],
        Arc::new(Usage::in_memory()),
    );
    let item = e.item("n:1").unwrap().unwrap();
    assert_eq!(item.properties.len(), 1);
}

#[test]
fn doctor_lists_describers_as_components() {
    let e = engine();
    assert!(
        e.components()
            .iter()
            .any(|c| c.role == "describer" && c.name == "sizes")
    );
}
