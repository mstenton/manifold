//! One shape on every path: a row (default action and a count of the rest)
//! with the described properties, whether it comes from a query result or a
//! watch update; `item` is the whole item.

use manifold_core::protocol::Response;
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Action, Adapter, Cancel, Candidate, Client, Described, Describer, Integrator, Item, Outcome,
    Provider, Query, Registry, Sink, client::Watch,
};
use std::sync::Arc;

struct Docs;
impl Provider for Docs {
    fn name(&self) -> &str {
        "docs"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.offer(vec![Candidate::new(Item::new(
            "doc:1", "docs", "doc", "doc 1",
        ))]);
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "doc:1").then(|| Item::new(id, "docs", "doc", id))
    }
}
struct Three;
impl Adapter for Three {
    fn name(&self) -> &str {
        "three"
    }
    fn actions(&self, _: &Item) -> Vec<Action> {
        vec![
            Action::new("a", "A").as_default(),
            Action::new("b", "B"),
            Action::new("c", "C"),
        ]
    }
}
struct Runs;
impl Integrator for Runs {
    fn name(&self) -> &str {
        "runs"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(&self, _: &Item, _: &Action, _: &manifold_core::Context) -> Result<Outcome, String> {
        Ok(Outcome::Done)
    }
}
struct Big;
impl Describer for Big {
    fn name(&self) -> &str {
        "big"
    }
    fn listed(&self, _: &Item) -> Described {
        Described::default().property("big", 1)
    }
}

#[test]
fn a_query_result_and_a_watch_update_carry_the_same_row_and_item_carries_all() {
    let registry = Registry::new()
        .provider(Arc::new(Docs))
        .unwrap()
        .describer(Arc::new(Big))
        .unwrap()
        .adapter(Arc::new(Three))
        .integrator(Arc::new(Runs));
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "t".into(),
        build: "t".into(),
    };
    std::thread::spawn(move || server::serve(registry, info, listener));
    let mut c = Client::connect(&run_dir.join(server::SOCKET_NAME)).unwrap();
    c.hello("t", "t").unwrap();

    let row_of = |i: &Item| {
        (
            i.actions.len(),
            i.more_actions,
            i.properties.get("big").cloned(),
        )
    };
    let result = c.query("").unwrap();
    let from_query = row_of(&result.items[0]);
    assert_eq!(from_query, (1, 2, Some(1.into())));

    for (n, what) in [
        Watch::Items(vec!["doc:1".into()]),
        Watch::Detail("doc:1".into()),
    ]
    .into_iter()
    .enumerate()
    {
        c.watch(7 + n as u64, what, Some(100)).unwrap();
        let from_watch = loop {
            if let Response::Update { changed, .. } = c.recv().unwrap() {
                break row_of(&changed[0].item);
            }
        };
        assert_eq!(from_watch, from_query);
    }
    let whole = c.item("doc:1").unwrap().unwrap();
    assert_eq!(row_of(&whole), (3, 0, Some(1.into())));
}
