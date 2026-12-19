//! A query that has nothing to wait for returns when its providers do. The
//! engine's sender thread used to sleep in 10 ms steps and the query waited for
//! it, so no query, however fast, took under 10 ms.

use manifold_core::engine::Engine;
use manifold_core::{Cancel, Item, Provider, Query, Registry, Sink};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A provider that is busy for a while, as a scan of a big index is, and then
/// answers: the sender thread is in the middle of its wait when it finishes.
struct Busy;

const BUSY: Duration = Duration::from_millis(23);

impl Provider for Busy {
    fn name(&self) -> &str {
        "busy"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        std::thread::sleep(BUSY);
        sink.emit(vec![Item::new("a", "d", "t", "alpha")]);
    }
    fn resolve(&self, _: &str) -> Option<Item> {
        None
    }
}

#[test]
fn a_query_returns_when_its_provider_does_not_at_the_next_tick() {
    let engine = Engine::new(Registry::new().provider(Arc::new(Busy)).unwrap());
    let mut late = Vec::new();
    for _ in 0..25 {
        let started = Instant::now();
        let mut got = 0;
        engine.query("alpha", None, None, &Cancel::new(), &mut |items| {
            got = items.len()
        });
        late.push(started.elapsed().saturating_sub(BUSY));
        assert_eq!(got, 1);
    }
    // What the query adds to its provider's time. A poll in 10 ms steps adds
    // 5 ms on average (up to 10); waiting for the provider adds well under 1.
    late.sort();
    let median = late[late.len() / 2];
    assert!(
        median < Duration::from_millis(3),
        "median {median:?} of {late:?}"
    );
}
