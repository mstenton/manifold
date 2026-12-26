//! A relation answered by a filter: the files an app opens. A describer makes
//! the test, the providers of the target domain apply it (or the core does),
//! and a newer query stops a pass that is still running.

use manifold_core::engine::{Engine, Snapshot};
use manifold_core::protocol::Response;
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Answer, Cancel, Candidate, Described, Describer, Filter, Item, Order, Provider, Query,
    Registry, Relation, RelationSpec, Sink, Sketch,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Apps (`app:NAME`) and docs (`doc N`), `docs` of them. Each doc is tested by
/// the query's filter before it is built when `pushes` is set (and the pass
/// stops when cancelled); otherwise the filter is ignored, as a provider that
/// does not know about filters would.
struct Library {
    docs: usize,
    pushes: bool,
    built: Arc<AtomicUsize>,
}

impl Provider for Library {
    fn name(&self) -> &str {
        "library"
    }
    fn serves(&self, domain: &str) -> bool {
        domain == "docs" || domain == "apps"
    }
    fn query(&self, q: &Query, cancel: &Cancel, sink: &mut Sink) {
        if q.relation.is_some() || q.domain.as_deref() == Some("apps") {
            return;
        }
        let mut out = Vec::new();
        for n in 0..self.docs {
            if cancel.is_cancelled() {
                return;
            }
            let name = format!("doc {n}");
            if self.pushes
                && let Some(filter) = &q.filter
                && !filter.allows(&Sketch {
                    name: &name,
                    kind: "doc",
                })
            {
                continue;
            }
            self.built.fetch_add(1, Ordering::SeqCst);
            out.push(
                Candidate::new(Item::new(format!("doc:{n}"), "docs", "doc", &name)).name(name),
            );
        }
        sink.offer(out);
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        if id.starts_with("app:") {
            return Some(Item::new(id, "apps", "app", id));
        }
        id.starts_with("doc:")
            .then(|| Item::new(id, "docs", "doc", id))
    }
}

/// Apps have the relation `opens`: the docs whose number ends in `digit`.
struct Opener {
    digit: char,
    /// How long each test takes (a slow predicate, to be cancelled in the middle).
    cost: Duration,
    tested: Arc<AtomicUsize>,
}

impl Describer for Opener {
    fn name(&self) -> &str {
        "opener"
    }
    fn listed(&self, item: &Item) -> Described {
        let mut said = Described::default();
        if item.domain == "apps" {
            said.relations.push(Relation::queried("opens"));
        }
        said
    }
    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new(
            "opens",
            "Opens",
            Answer::Filter {
                domain: "docs".into(),
            },
        )]
    }
    fn filter(&self, item: &Item, relation: &str) -> Option<Filter> {
        (relation == "opens" && item.domain == "apps").then(|| {
            let (digit, cost, tested) = (self.digit, self.cost, Arc::clone(&self.tested));
            Filter::new(move |s: &Sketch| {
                tested.fetch_add(1, Ordering::SeqCst);
                if !cost.is_zero() {
                    std::thread::sleep(cost);
                }
                s.name.ends_with(digit)
            })
        })
    }
}

struct Rig {
    registry: Registry,
    built: Arc<AtomicUsize>,
    tested: Arc<AtomicUsize>,
}

fn rig(docs: usize, pushes: bool, cost: Duration) -> Rig {
    let built = Arc::new(AtomicUsize::new(0));
    let tested = Arc::new(AtomicUsize::new(0));
    let registry = Registry::new()
        .provider(Arc::new(Library {
            docs,
            pushes,
            built: Arc::clone(&built),
        }))
        .unwrap()
        .describer(Arc::new(Opener {
            digit: '7',
            cost,
            tested: Arc::clone(&tested),
        }))
        .unwrap();
    Rig {
        registry,
        built,
        tested,
    }
}

fn opens(e: &Engine, app: &str, text: &str, cancel: &Cancel) -> (Snapshot, Option<String>) {
    let last = Mutex::new(Snapshot::default());
    let outcome = e.query_relation(
        text,
        None,
        Some(app),
        Some("opens"),
        Order::Stable,
        false,
        cancel,
        &|s| *last.lock().unwrap() = s,
    );
    (last.into_inner().unwrap(), outcome.error)
}

fn labels(s: &Snapshot) -> Vec<&str> {
    s.items.iter().map(|i| i.label.as_str()).collect()
}

#[test]
fn what_a_filter_passes_is_the_relations_answer_whether_or_not_the_provider_applied_it() {
    for pushes in [true, false] {
        let r = rig(40, pushes, Duration::ZERO);
        let e = Engine::new(r.registry);
        let (s, error) = opens(&e, "app:viewer", "", &Cancel::new());
        assert_eq!(error, None);
        assert_eq!(
            labels(&s),
            ["doc 17", "doc 27", "doc 37", "doc 7"],
            "pushes: {pushes}"
        );
        // Text narrows it further, by the same ranking as any search.
        let (s, _) = opens(&e, "app:viewer", "27", &Cancel::new());
        assert_eq!(labels(&s), ["doc 27"]);
        // A provider that pushes the test builds only what passes; one that
        // ignores it builds everything and the core drops the rest.
        let built = r.built.load(Ordering::SeqCst);
        assert_eq!(
            built,
            if pushes { 4 + 4 } else { 40 + 40 },
            "pushes: {pushes}"
        );
    }
}

#[test]
fn the_relation_is_declared_listed_and_has_one_answerer() {
    let r = rig(3, true, Duration::ZERO);
    let e = Engine::new(r.registry);
    let rels = e
        .relations_of("app:viewer", &Cancel::new())
        .unwrap()
        .unwrap();
    assert_eq!(
        rels.iter()
            .map(|r| (r.name.as_str(), r.label.as_str(), r.kind.as_str()))
            .collect::<Vec<_>>(),
        [("opens", "Opens", "queried")]
    );
    // A second describer answering the same name is an error naming both.
    let again = rig(3, true, Duration::ZERO)
        .registry
        .describer(Arc::new(Opener {
            digit: '1',
            cost: Duration::ZERO,
            tested: Arc::default(),
        }));
    let Err(error) = again else {
        panic!("a second answerer was accepted")
    };
    assert!(
        error.contains("'opens'") && error.contains("opener"),
        "{error}"
    );
    // An item the describer has nothing to say from has nothing to follow.
    let (_, error) = opens(&e, "doc:1", "", &Cancel::new());
    assert!(error.unwrap().contains("has no relation 'opens'"));
}

#[test]
fn cancelling_stops_a_pass_in_the_middle() {
    let r = rig(5_000, true, Duration::from_micros(200));
    let e = Engine::new(r.registry);
    let cancel = Cancel::new();
    let stop = cancel.clone();
    let tested = Arc::clone(&r.tested);
    let watcher = std::thread::spawn(move || {
        while tested.load(Ordering::SeqCst) < 100 {
            std::thread::sleep(Duration::from_millis(1));
        }
        stop.cancel();
    });
    let started = Instant::now();
    opens(&e, "app:viewer", "", &cancel);
    watcher.join().unwrap();
    let tested = r.tested.load(Ordering::SeqCst);
    assert!(
        tested < 1_000 && started.elapsed() < Duration::from_millis(900),
        "{tested} tests in {:?}: the pass ran on after the cancel",
        started.elapsed()
    );
}

#[test]
fn a_newer_query_on_the_connection_cancels_the_running_pass_of_a_relation() {
    let r = rig(20_000, true, Duration::from_micros(100));
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    let registry = r.registry;
    std::thread::spawn(move || server::serve(registry, info, listener));
    let mut c = manifold_core::Client::connect(&run_dir.join(server::SOCKET_NAME)).unwrap();
    c.hello("test", "test").unwrap();

    c.set_relation(Some("opens"));
    let slow = c.start_query_with(None, Some("app:viewer"), "").unwrap();
    while r.tested.load(Ordering::SeqCst) < 50 {
        std::thread::sleep(Duration::from_millis(1));
    }
    c.set_relation(None);
    let newer = c.start_query_with(Some("apps"), None, "").unwrap();
    // The newer query is answered, and the older one never is.
    loop {
        match c.recv().unwrap() {
            Response::Results {
                generation, done, ..
            } => {
                assert_ne!(generation, slow, "a stale answer");
                if generation == newer && done {
                    break;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    // The pass stops: the number of tests settles far short of the 20,000.
    std::thread::sleep(Duration::from_millis(100));
    let settled = r.tested.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.tested.load(Ordering::SeqCst), settled, "still running");
    assert!(settled < 5_000, "{settled} of 20000 tests ran");
}
