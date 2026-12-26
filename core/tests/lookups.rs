//! `item`, `doctor`, `prefixes` and `scopes` run off the connection's reader
//! thread: while one is slow the connection still unwatches, queries and
//! answers other lookups, and closing the connection cancels what is running.

use manifold_core::protocol::{Request, Response};
use manifold_core::server::{self, MAX_LOOKUPS_PER_CONNECTION, ServerInfo};
use manifold_core::{
    Cancel, Candidate, Client, Item, Order, Provider, Query, Registry, Sink, Watch,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// Knows `quick` at once and `stuck`, which a look at blocks until cancelled.
#[derive(Default)]
struct Stuck {
    waiting: AtomicUsize,
    saw_cancel: AtomicBool,
}

impl Provider for Stuck {
    fn name(&self) -> &str {
        "stuck"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.offer(vec![Candidate::new(self.resolve("quick").unwrap())]);
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "quick" || id == "stuck").then(|| Item::new(id, "things", "thing", id))
    }
    fn lookup(&self, id: &str, cancel: &Cancel) -> Option<Item> {
        if id != "stuck" {
            return self.resolve(id);
        }
        self.waiting.fetch_add(1, SeqCst);
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            if cancel.is_cancelled() {
                self.saw_cancel.store(true, SeqCst);
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

fn start(p: Arc<Stuck>) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    let registry = Registry::new().provider(p).unwrap();
    std::thread::spawn(move || server::serve(registry, info, listener));
    (dir, run_dir.join(server::SOCKET_NAME))
}

fn connect(socket: &std::path::Path) -> Client {
    let mut c = Client::connect(socket).unwrap();
    c.hello("test", "test").unwrap();
    c.set_order(Order::Stable);
    c
}

fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !cond() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_slow_item_does_not_stop_the_connection_answering() {
    let p = Arc::new(Stuck::default());
    let (_dir, socket) = start(Arc::clone(&p));
    let mut c = connect(&socket);
    c.send(&Request::Item {
        detail: false,
        id: 900,
        item: "stuck".into(),
    })
    .unwrap();
    eventually("the lookup started", || p.waiting.load(SeqCst) == 1);

    let began = Instant::now();
    // A watch can be opened and closed...
    c.watch(1, Watch::Items(vec!["quick".into()]), Some(100))
        .unwrap();
    c.unwatch(1).unwrap();
    // ...a newer query is answered...
    let found = c.query("quick").unwrap();
    assert_eq!(found.items.len(), 1);
    // ...and so are the other lookups.
    assert_eq!(c.item("quick").unwrap().unwrap().id, "quick");
    assert!(!c.doctor().unwrap().is_empty());
    c.prefixes().unwrap();
    c.scopes().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "the connection waited for the slow item: {:?}",
        began.elapsed()
    );
    assert!(!p.saw_cancel.load(SeqCst), "nothing cancelled it yet");
}

#[test]
fn closing_the_connection_cancels_a_lookup_in_progress() {
    let p = Arc::new(Stuck::default());
    let (_dir, socket) = start(Arc::clone(&p));
    let mut c = connect(&socket);
    c.send(&Request::Item {
        detail: false,
        id: 1,
        item: "stuck".into(),
    })
    .unwrap();
    eventually("the lookup started", || p.waiting.load(SeqCst) == 1);
    drop(c);
    eventually("the provider saw the cancel", || p.saw_cancel.load(SeqCst));
}

#[test]
fn a_connection_cannot_pile_up_lookups_without_limit() {
    let p = Arc::new(Stuck::default());
    let (_dir, socket) = start(Arc::clone(&p));
    let mut c = connect(&socket);
    for n in 0..=MAX_LOOKUPS_PER_CONNECTION as u64 {
        c.send(&Request::Item {
            detail: false,
            id: n + 1,
            item: "stuck".into(),
        })
        .unwrap();
    }
    // The first MAX are held; the one past them is refused, by id.
    let over = MAX_LOOKUPS_PER_CONNECTION as u64 + 1;
    c.set_silence(Duration::from_secs(5)).unwrap();
    loop {
        match c.recv().unwrap() {
            Response::Error {
                id: Some(id),
                message,
                ..
            } => {
                assert_eq!(id, over, "{message}");
                assert!(message.contains("too many requests"), "{message}");
                break;
            }
            Response::Alive | Response::Hello(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}
