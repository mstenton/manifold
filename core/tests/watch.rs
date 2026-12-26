//! The hub: what a watch sees, how often, and what is left when it ends.
//! Providers here are fakes of each kind (static, sampled, pushed), because the
//! core must work the same whatever a source is.

use manifold_core::engine::{Engine, Target, WatchQuery};
use manifold_core::watch::{Event, Hub, MAX_WATCHES, MIN_INTERVAL, Update};
use manifold_core::{
    Bell, Cancel, Candidate, Item, Live, Order, Provider, Query, Registry, Sink, Watching,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A source of one item, `g`, whose label is a number.
struct Gauge {
    name: &'static str,
    id: &'static str,
    mode: Live,
    /// The truth. A sampled gauge shows `reading`, copied from it by `sample`.
    world: AtomicU64,
    reading: AtomicU64,
    samples: AtomicUsize,
    present: AtomicBool,
    bell: Mutex<Option<Bell>>,
    /// How long `resolve` takes.
    slow: Duration,
}

impl Gauge {
    fn new(name: &'static str, id: &'static str, mode: Live) -> Arc<Self> {
        Arc::new(Gauge {
            name,
            id,
            mode,
            world: AtomicU64::new(0),
            reading: AtomicU64::new(0),
            samples: AtomicUsize::new(0),
            present: AtomicBool::new(true),
            bell: Mutex::new(None),
            slow: Duration::ZERO,
        })
    }

    fn set(&self, n: u64) {
        self.world.store(n, SeqCst);
        if self.mode == Live::Pushed
            && let Some(bell) = &*self.bell.lock().unwrap()
        {
            bell.ring();
        }
    }

    fn item(&self) -> Option<Item> {
        std::thread::sleep(self.slow);
        self.present.load(SeqCst).then(|| {
            let shown = match self.mode {
                Live::Sampled { .. } => self.reading.load(SeqCst),
                _ => self.world.load(SeqCst),
            };
            Item::new(self.id, "things", "thing", format!("{shown}"))
        })
    }
}

impl Provider for Gauge {
    fn name(&self) -> &str {
        self.name
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        if let Some(item) = self.item() {
            sink.offer(vec![Candidate::new(item)]);
        }
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == self.id).then(|| self.item()).flatten()
    }
    fn live(&self, what: Watching<'_>) -> Live {
        match what {
            Watching::Item(id) if id != self.id => Live::Static,
            _ => self.mode,
        }
    }
    fn sample(&self) {
        self.samples.fetch_add(1, SeqCst);
        self.reading.store(self.world.load(SeqCst), SeqCst);
    }
    fn attach(&self, bell: Bell) {
        *self.bell.lock().unwrap() = Some(bell);
    }
}

struct World {
    hub: Hub,
    engine: Arc<Mutex<Arc<Engine>>>,
}

impl World {
    fn new(providers: Vec<Arc<Gauge>>) -> Self {
        let engine = Arc::new(Mutex::new(Arc::new(build(providers))));
        let shared = Arc::clone(&engine);
        let hub = Hub::new(move || Arc::clone(&shared.lock().unwrap()));
        hub.attach(&engine.lock().unwrap());
        World { hub, engine }
    }

    fn install(&self, providers: Vec<Arc<Gauge>>) {
        let new = Arc::new(build(providers));
        self.hub.attach(&new);
        *self.engine.lock().unwrap() = new;
        self.hub.reloaded();
    }

    fn watch(
        &self,
        target: Target,
        interval: Duration,
    ) -> (manifold_core::watch::WatchHandle, Receiver<Event>) {
        let (tx, rx) = channel();
        let handle = self
            .hub
            .watch(target, interval, move |e| tx.send(e).is_ok())
            .unwrap();
        (handle, rx)
    }
}

fn build(providers: Vec<Arc<Gauge>>) -> Engine {
    let mut r = Registry::new();
    for p in providers {
        r = r.provider(p).unwrap();
    }
    Engine::new(r)
}

fn ids(of: &[&str]) -> Target {
    Target::Items(of.iter().map(|s| s.to_string()).collect())
}

fn update(rx: &Receiver<Event>, within: Duration) -> Option<Update> {
    match rx.recv_timeout(within) {
        Ok(Event::Update(u)) => Some(u),
        Ok(Event::Failed(e)) => panic!("failed: {e}"),
        Err(_) => None,
    }
}

fn label(u: &Update) -> &str {
    &u.changed[0].item.label
}

const STEP: Duration = Duration::from_millis(100);
const SAMPLED: Live = Live::Sampled {
    every: Duration::from_millis(100),
};

/// Wait for `cond`, up to two seconds.
fn eventually(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(2);
    while !cond() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_pushed_change_is_sent_when_the_bell_rings_and_not_before_the_interval() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let started = Instant::now();
    let (_h, rx) = w.watch(ids(&["g"]), Duration::from_millis(400));
    let first = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!((first.seq, label(&first)), (1, "0"));
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "the baseline is at once"
    );
    g.set(7);
    let second = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!((second.seq, label(&second)), (2, "7"));
    assert!(
        started.elapsed() >= Duration::from_millis(390),
        "never faster than asked: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_burst_of_rings_within_an_interval_is_one_update_with_the_latest_value() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let (_h, rx) = w.watch(ids(&["g"]), Duration::from_millis(300));
    update(&rx, Duration::from_secs(1)).unwrap();
    for n in 1..=20 {
        g.set(n);
    }
    let u = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(label(&u), "20");
    assert!(
        update(&rx, Duration::from_millis(700)).is_none(),
        "nothing more was said"
    );
}

#[test]
fn a_ring_that_changes_nothing_sends_nothing() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let (_h, rx) = w.watch(ids(&["g"]), STEP);
    update(&rx, Duration::from_secs(1)).unwrap();
    g.set(0);
    g.set(0);
    assert!(update(&rx, Duration::from_millis(500)).is_none());
}

#[test]
fn a_static_source_is_asked_once_and_never_sampled() {
    let g = Gauge::new("g", "g", Live::Static);
    let w = World::new(vec![g.clone()]);
    let (_h, rx) = w.watch(ids(&["g"]), STEP);
    update(&rx, Duration::from_secs(1)).unwrap();
    g.set(5);
    assert!(
        update(&rx, Duration::from_millis(500)).is_none(),
        "it said it does not change"
    );
    assert_eq!(g.samples.load(SeqCst), 0);
    w.install(vec![g.clone()]);
    let u = update(&rx, Duration::from_secs(1)).expect("a reload makes every watch look again");
    assert_eq!(label(&u), "5");
}

#[test]
fn a_sampled_source_is_sampled_once_per_period_for_all_its_watches() {
    let g = Gauge::new("g", "g", SAMPLED);
    let w = World::new(vec![g.clone()]);
    let watches: Vec<_> = (0..5).map(|_| w.watch(ids(&["g"]), STEP)).collect();
    for (_, rx) in &watches {
        update(rx, Duration::from_secs(1)).unwrap();
    }
    g.set(9);
    for (_, rx) in &watches {
        assert_eq!(label(&update(rx, Duration::from_secs(1)).unwrap()), "9");
    }
    std::thread::sleep(Duration::from_secs(1));
    let n = g.samples.load(SeqCst);
    // One sampler at 100 ms for a second and a bit: about a dozen, never five times that.
    assert!((8..=20).contains(&n), "{n} samples for 5 watches");
}

#[test]
fn the_period_is_the_fastest_watchers_interval_and_never_below_what_the_source_allows() {
    let g = Gauge::new(
        "g",
        "g",
        Live::Sampled {
            every: Duration::from_millis(300),
        },
    );
    let w = World::new(vec![g.clone()]);
    let (_h, _rx) = w.watch(ids(&["g"]), STEP);
    std::thread::sleep(Duration::from_millis(1500));
    let n = g.samples.load(SeqCst);
    assert!(
        (4..=7).contains(&n),
        "the floor is 300 ms, not 100: {n} samples in 1.5 s"
    );
}

#[test]
fn no_watchers_means_no_sampling_and_no_threads() {
    let g = Gauge::new("g", "g", SAMPLED);
    let w = World::new(vec![g.clone()]);
    assert_eq!(w.hub.threads(), 0);
    {
        let (_h, rx) = w.watch(ids(&["g"]), STEP);
        update(&rx, Duration::from_secs(1)).unwrap();
        eventually("a sampler runs", || g.samples.load(SeqCst) >= 3);
        assert!(w.hub.threads() >= 2, "a watch and its sampler");
    }
    eventually("every thread ends", || w.hub.threads() == 0);
    assert_eq!(w.hub.watches(), 0);
    let after = g.samples.load(SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        g.samples.load(SeqCst),
        after,
        "nobody watches: nobody samples"
    );
}

#[test]
fn an_item_that_goes_away_is_removed_and_one_that_returns_is_changed() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let (_h, rx) = w.watch(ids(&["g", "nobody"]), STEP);
    let first = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(first.removed, ["nobody"], "asked for, not there");
    g.present.store(false, SeqCst);
    g.set(1);
    let gone = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(gone.removed, ["g"]);
    g.present.store(true, SeqCst);
    g.set(2);
    let back = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(label(&back), "2");
}

#[test]
fn a_query_watch_sees_a_list_change() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let q = Target::Query(WatchQuery {
        text: String::new(),
        domain: Some("things".into()),
        scope: None,
        relation: None,
        order: Order::Stable,
        literal: false,
    });
    let (_h, rx) = w.watch(q, STEP);
    let first = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(first.order.as_deref(), Some(&["g".to_string()][..]));
    g.present.store(false, SeqCst);
    g.set(1);
    let gone = update(&rx, Duration::from_secs(1)).unwrap();
    assert_eq!(
        (gone.removed.as_slice(), gone.order.as_deref()),
        (&["g".to_string()][..], Some(&[][..]))
    );
}

#[test]
fn a_blocking_look_stalls_only_its_own_watch() {
    let fast = Gauge::new("fast", "f", Live::Pushed);
    let mut slow = Gauge::new("slow", "s", Live::Static);
    Arc::get_mut(&mut slow).unwrap().slow = Duration::from_millis(1200);
    let w = World::new(vec![fast.clone(), slow]);
    let (_a, _slow_rx) = w.watch(ids(&["s"]), STEP);
    let (_b, rx) = w.watch(ids(&["f"]), STEP);
    // `s` is being looked at (for 1.2 s); `f` does not wait for it. (Resolving
    // `f` also asks the slow provider, so give that its time too.)
    let t = Instant::now();
    update(&rx, Duration::from_secs(3)).unwrap();
    assert!(
        t.elapsed() < Duration::from_millis(600),
        "{:?}",
        t.elapsed()
    );
    // The point: while one is blocked, an independent engine call still works.
    fast.set(1);
    assert!(
        update(&rx, Duration::from_millis(800)).is_some(),
        "the other watch is still blocked in its look"
    );
}

#[test]
fn a_watch_that_fails_says_so_and_is_gone() {
    let g = Gauge::new("g", "g", Live::Static);
    let w = World::new(vec![g]);
    let q = Target::Query(WatchQuery {
        text: String::new(),
        domain: None,
        scope: Some("no-such-scope".into()),
        relation: None,
        order: Order::Stable,
        literal: false,
    });
    let (_h, rx) = w.watch(q, STEP);
    match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        Event::Failed(message) => assert!(message.contains("no-such-scope"), "{message}"),
        other => panic!("{other:?}"),
    }
    eventually("the watch is gone", || {
        w.hub.watches() == 0 && w.hub.threads() == 0
    });
}

#[test]
fn a_listener_that_goes_away_ends_the_watch() {
    let g = Gauge::new("g", "g", Live::Pushed);
    let w = World::new(vec![g.clone()]);
    let (h, rx) = w.watch(ids(&["g"]), STEP);
    update(&rx, Duration::from_secs(1)).unwrap();
    drop(rx);
    g.set(1);
    eventually("the watch ended by itself", || w.hub.watches() == 0);
    drop(h);
    eventually("no threads", || w.hub.threads() == 0);
}

#[test]
fn the_interval_has_a_floor_and_the_number_of_watches_a_ceiling() {
    let g = Gauge::new("g", "g", Live::Static);
    let w = World::new(vec![g]);
    let (h, _rx) = w.watch(ids(&["g"]), Duration::from_millis(5));
    assert_eq!(h.interval(), MIN_INTERVAL);
    let mut held = Vec::new();
    for _ in 1..MAX_WATCHES {
        held.push(w.watch(ids(&["g"]), Duration::from_secs(60)));
    }
    let err = w
        .hub
        .watch(ids(&["g"]), STEP, |_| true)
        .err()
        .expect("the 257th is refused");
    assert!(err.contains("256"), "{err}");
    drop(held);
    drop(h);
    eventually("all gone", || w.hub.watches() == 0 && w.hub.threads() == 0);
}
