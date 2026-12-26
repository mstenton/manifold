//! The detail tier: what costs a read to find out. Asked for by `item` and by
//! one watched item, never for a list of rows; limited in how many reads run.

use manifold_core::engine::{DETAIL_QUEUED, DETAIL_RUNNING, Engine};
use manifold_core::protocol::Response;
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Cached, Cancel, Candidate, Client, Described, Describer, Item, Provider, Query, Registry, Sink,
    client::Watch,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Documents `doc:N`, listed by any query.
struct Docs;

impl Provider for Docs {
    fn name(&self) -> &str {
        "docs"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.offer(
            (1..=3)
                .map(|n| {
                    Candidate::new(Item::new(
                        format!("doc:{n}"),
                        "docs",
                        "doc",
                        format!("doc {n}"),
                    ))
                })
                .collect(),
        );
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        id.starts_with("doc:")
            .then(|| Item::new(id, "docs", "doc", id))
    }
}

/// Reads "pages" for a doc: slow, remembered, and holdable shut by a test.
#[derive(Default)]
struct Pages {
    known: Mutex<HashSet<String>>,
    reads: AtomicUsize,
    inside: AtomicUsize,
    most_inside: AtomicUsize,
    /// While true, `detail` waits.
    held: Mutex<bool>,
    released: Condvar,
    /// Also claims this property in detail (to cause a clash).
    claims: Option<&'static str>,
}

impl Pages {
    fn hold(&self, on: bool) {
        *self.held.lock().unwrap() = on;
        self.released.notify_all();
    }
}

impl Describer for Pages {
    fn name(&self) -> &str {
        "pages"
    }
    fn detail(&self, item: &Item, cancel: &Cancel) -> Described {
        let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_inside.fetch_max(now, Ordering::SeqCst);
        let mut held = self.held.lock().unwrap();
        while *held && !cancel.is_cancelled() {
            held = self
                .released
                .wait_timeout(held, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        drop(held);
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.known.lock().unwrap().insert(item.id.clone());
        self.inside.fetch_sub(1, Ordering::SeqCst);
        let said = Described::default().property("pages", 42);
        match self.claims {
            Some(name) => said.property(name, 1),
            None => said,
        }
    }
    fn cached_detail(&self, item: &Item) -> Cached {
        if self.known.lock().unwrap().contains(&item.id) {
            let said = Described::default().property("pages", 42);
            Cached::Ready(match self.claims {
                Some(name) => said.property(name, 1),
                None => said,
            })
        } else {
            Cached::Missing
        }
    }
}

/// Says `claims` already, in the listed tier.
struct Listed(&'static str);

impl Describer for Listed {
    fn name(&self) -> &str {
        "listed"
    }
    fn listed(&self, _: &Item) -> Described {
        Described::default().property(self.0, 1)
    }
}

fn engine(pages: &Arc<Pages>) -> Engine {
    Engine::new(
        Registry::new()
            .provider(Arc::new(Docs))
            .unwrap()
            .describer(pages.clone())
            .unwrap(),
    )
}

#[test]
fn detail_is_read_for_an_item_asked_with_detail_and_never_for_rows_or_a_plain_item() {
    let pages = Arc::new(Pages::default());
    let e = engine(&pages);
    let plain = e.item("doc:1").unwrap().unwrap();
    assert!(!plain.properties.contains_key("pages"));
    let mut rows = Vec::new();
    e.query("", None, None, &Cancel::new(), &mut |b| rows.extend(b));
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| !r.properties.contains_key("pages")));
    assert_eq!(pages.reads.load(Ordering::SeqCst), 0);

    let detailed = e.item_detailed("doc:1", &Cancel::new()).unwrap().unwrap();
    assert_eq!(detailed.properties["pages"], 42);
    // Everything else about the item is what the plain tier says.
    assert_eq!(
        (detailed.id.as_str(), detailed.actions.len()),
        (plain.id.as_str(), plain.actions.len())
    );
    assert_eq!(e.item_detailed("nope", &Cancel::new()).unwrap(), None);
}

#[test]
fn detail_obeys_the_one_author_rule_against_what_the_item_already_has() {
    let pages = Arc::new(Pages {
        claims: Some("title"),
        ..Default::default()
    });
    let e = Engine::new(
        Registry::new()
            .provider(Arc::new(Docs))
            .unwrap()
            .describer(Arc::new(Listed("title")))
            .unwrap()
            .describer(pages)
            .unwrap(),
    );
    let error = e.item_detailed("doc:1", &Cancel::new()).unwrap_err();
    assert!(
        error.contains("property 'title'")
            && error.contains("what the item already had")
            && error.contains("describer 'pages'"),
        "{error}"
    );
}

#[test]
fn at_most_four_reads_run_and_eight_wait_and_the_rest_are_refused() {
    let pages = Arc::new(Pages::default());
    pages.hold(true);
    let e = Arc::new(engine(&pages));
    let total = DETAIL_RUNNING + DETAIL_QUEUED;
    let mut threads = Vec::new();
    for n in 0..total {
        let e = Arc::clone(&e);
        threads.push(std::thread::spawn(move || {
            e.item_detailed(&format!("doc:{n}"), &Cancel::new())
        }));
        // Let each take its place (a running slot, then the queue) in order.
        std::thread::sleep(Duration::from_millis(15));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while pages.inside.load(Ordering::SeqCst) < DETAIL_RUNNING {
        assert!(Instant::now() < deadline, "reads never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pages.inside.load(Ordering::SeqCst), DETAIL_RUNNING);
    // One more than there is room for: refused, at once, and says so.
    let refused = e.item_detailed("doc:99", &Cancel::new()).unwrap_err();
    assert!(refused.contains("detail is busy"), "{refused}");
    pages.hold(false);
    for t in threads {
        assert!(t.join().unwrap().unwrap().is_some());
    }
    assert_eq!(pages.most_inside.load(Ordering::SeqCst), DETAIL_RUNNING);
    assert_eq!(pages.reads.load(Ordering::SeqCst), total);
}

#[test]
fn a_cancelled_request_leaves_the_queue_without_reading() {
    let pages = Arc::new(Pages::default());
    pages.hold(true);
    let e = Arc::new(engine(&pages));
    let mut running = Vec::new();
    for n in 0..DETAIL_RUNNING {
        let e = Arc::clone(&e);
        running.push(std::thread::spawn(move || {
            e.item_detailed(&format!("doc:{n}"), &Cancel::new())
        }));
    }
    while pages.inside.load(Ordering::SeqCst) < DETAIL_RUNNING {
        std::thread::sleep(Duration::from_millis(5));
    }
    let cancel = Cancel::new();
    let waiting = {
        let (e, cancel) = (Arc::clone(&e), cancel.clone());
        std::thread::spawn(move || e.item_detailed("doc:50", &cancel))
    };
    std::thread::sleep(Duration::from_millis(60));
    cancel.cancel();
    assert_eq!(waiting.join().unwrap().unwrap_err(), "cancelled");
    pages.hold(false);
    for t in running {
        t.join().unwrap().unwrap();
    }
    assert_eq!(pages.reads.load(Ordering::SeqCst), DETAIL_RUNNING);
}

fn serve(registry: Registry) -> (tempfile::TempDir, Client) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    std::thread::spawn(move || server::serve(registry, info, listener));
    let mut c = Client::connect(&run_dir.join(server::SOCKET_NAME)).unwrap();
    c.hello("test", "test").unwrap();
    (dir, c)
}

fn next_update(c: &mut Client) -> Vec<Item> {
    loop {
        if let Response::Update { changed, .. } = c.recv().unwrap() {
            return changed.into_iter().map(|c| c.item).collect();
        }
    }
}

#[test]
fn a_watched_item_comes_listed_at_once_and_changes_when_its_detail_is_read() {
    let pages = Arc::new(Pages::default());
    pages.hold(true);
    let registry = Registry::new()
        .provider(Arc::new(Docs))
        .unwrap()
        .describer(pages.clone())
        .unwrap();
    let (_dir, mut c) = serve(registry);
    c.watch(1, Watch::Detail("doc:1".into()), Some(100))
        .unwrap();
    // The listed item, while the read is still shut.
    let first = next_update(&mut c);
    assert_eq!(first.len(), 1);
    assert!(!first[0].properties.contains_key("pages"));
    // Opening the gate lets the read finish; the watch hears it by itself.
    pages.hold(false);
    let second = next_update(&mut c);
    assert_eq!(second[0].id, "doc:1");
    assert_eq!(second[0].properties["pages"], 42);
    // One read, however many times the watch looked.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(pages.reads.load(Ordering::SeqCst), 1);
}

#[test]
fn detail_is_for_one_watched_item_and_not_for_a_query_or_several() {
    let pages = Arc::new(Pages::default());
    let (_dir, mut c) = serve(
        Registry::new()
            .provider(Arc::new(Docs))
            .unwrap()
            .describer(pages)
            .unwrap(),
    );
    // Several ids: the wire refuses. (The client sends one id for Detail, so
    // build the request by hand.)
    c.send(&manifold_core::protocol::Request::Watch {
        id: 9,
        watch: 2,
        items: Some(vec!["doc:1".into(), "doc:2".into()]),
        query: None,
        interval_ms: None,
        detail: true,
    })
    .unwrap();
    loop {
        if let Response::Error { message, .. } = c.recv().unwrap() {
            assert!(
                message.contains("detail is for one watched item"),
                "{message}"
            );
            break;
        }
    }
}

#[test]
fn a_describer_that_does_not_know_an_item_is_not_asked_and_detail_adds_nothing() {
    struct Nothing;
    impl Describer for Nothing {
        fn name(&self) -> &str {
            "nothing"
        }
    }
    let e = Engine::new(
        Registry::new()
            .provider(Arc::new(Docs))
            .unwrap()
            .describer(Arc::new(Nothing))
            .unwrap(),
    );
    let plain = e.item("doc:1").unwrap().unwrap();
    assert_eq!(
        e.item_detailed("doc:1", &Cancel::new()).unwrap().unwrap(),
        plain
    );
}
