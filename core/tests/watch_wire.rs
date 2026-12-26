//! Watches over a real socket: several on one connection, what ends them, what
//! the daemon says about them, and that it says it is alive.

use manifold_core::protocol::{Request, Response, WatchQuery};
use manifold_core::server::{self, Reload, ServerInfo};
use manifold_core::{
    Bell, Cancel, Candidate, Client, Item, Live, Order, Provider, Query, Registry, Sink, Watch,
    Watching,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A pushed source of one item `g`, whose label is a number.
struct Gauge {
    n: AtomicU64,
    bell: Mutex<Option<Bell>>,
}

impl Gauge {
    fn new(start: u64) -> Arc<Self> {
        Arc::new(Gauge {
            n: AtomicU64::new(start),
            bell: Mutex::new(None),
        })
    }
    fn set(&self, n: u64) {
        self.n.store(n, SeqCst);
        if let Some(b) = &*self.bell.lock().unwrap() {
            b.ring();
        }
    }
}

impl Provider for Gauge {
    fn name(&self) -> &str {
        "gauge"
    }
    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.offer(vec![Candidate::new(self.resolve("g").unwrap())]);
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "g").then(|| Item::new("g", "things", "thing", self.n.load(SeqCst).to_string()))
    }
    fn live(&self, what: Watching<'_>) -> Live {
        match what {
            Watching::Item("g") => Live::Pushed,
            Watching::Query(q) if q.domain.as_deref() == Some("things") => Live::Pushed,
            _ => Live::Static,
        }
    }
    fn attach(&self, bell: Bell) {
        *self.bell.lock().unwrap() = Some(bell);
    }
}

fn start(gauge: Arc<Gauge>, reload: Reload) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    let registry = Registry::new().provider(gauge).unwrap();
    std::thread::spawn(move || server::serve_with(registry, reload, info, listener));
    (dir, run_dir.join(server::SOCKET_NAME))
}

fn connect(socket: &std::path::Path) -> Client {
    let mut c = Client::connect(socket).unwrap();
    c.hello("test", "test").unwrap();
    c
}

fn ids(of: &[&str]) -> Watch {
    Watch::Items(of.iter().map(|s| s.to_string()).collect())
}

/// The next `update` of any watch (skipping `alive`), as (watch, seq, labels).
fn update(c: &mut Client, secs: u64) -> Option<(u64, u64, Vec<String>)> {
    let end = Instant::now() + Duration::from_secs(secs);
    c.set_silence(Duration::from_millis(50)).unwrap();
    loop {
        match c.recv() {
            Ok(Response::Update {
                watch,
                seq,
                changed,
                ..
            }) => {
                c.set_silence(Duration::from_secs(10)).unwrap();
                return Some((
                    watch,
                    seq,
                    changed.into_iter().map(|c| c.item.label).collect(),
                ));
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{e}"),
        }
        if Instant::now() > end {
            c.set_silence(Duration::from_secs(10)).unwrap();
            return None;
        }
    }
}

fn watches_open(socket: &std::path::Path) -> usize {
    connect(socket).status().unwrap().watches
}

fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !cond() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn several_watches_share_one_connection_and_each_update_names_its_watch() {
    let g = Gauge::new(1);
    let (_dir, socket) = start(g.clone(), Reload::default());
    let mut c = connect(&socket);
    assert_eq!(c.watch(1, ids(&["g"]), Some(100)).unwrap(), 100);
    let q = WatchQuery {
        text: String::new(),
        domain: Some("things".into()),
        scope: None,
        relation: None,
        order: Order::Stable,
        literal: false,
    };
    assert_eq!(c.watch(2, Watch::Query(q), Some(100)).unwrap(), 100);
    let mut baselines = vec![update(&mut c, 2).unwrap(), update(&mut c, 2).unwrap()];
    baselines.sort();
    assert_eq!(
        baselines,
        [(1, 1, vec!["1".to_string()]), (2, 1, vec!["1".to_string()])]
    );
    assert_eq!(c.status().unwrap().watches, 2);
    // A query on the same connection is not a watch and cancels nothing.
    let result = c.query_with(Some("things"), None, "").unwrap();
    assert_eq!(result.items.len(), 1);

    g.set(2);
    let mut seen = vec![update(&mut c, 2).unwrap(), update(&mut c, 2).unwrap()];
    seen.sort();
    assert_eq!(
        seen,
        [(1, 2, vec!["2".to_string()]), (2, 2, vec!["2".to_string()])]
    );
}

#[test]
fn watching_is_always_answered_before_the_first_update() {
    let (_dir, socket) = start(Gauge::new(1), Reload::default());
    let mut c = connect(&socket);
    for n in 1..=30 {
        // `watch` returns on `watching`; the baseline must come after it, never
        // be swallowed before it.
        c.watch(n, ids(&["g"]), Some(100)).unwrap();
    }
    let mut baselines = std::collections::BTreeSet::new();
    while baselines.len() < 30 {
        let (watch, seq, _) = update(&mut c, 3).expect("a baseline is missing");
        assert_eq!(seq, 1);
        baselines.insert(watch);
    }
}

#[test]
fn unwatch_ends_one_watch_and_the_connection_closing_ends_the_rest() {
    let g = Gauge::new(1);
    let (_dir, socket) = start(g.clone(), Reload::default());
    let mut c = connect(&socket);
    c.watch(1, ids(&["g"]), Some(100)).unwrap();
    c.watch(2, ids(&["g"]), Some(100)).unwrap();
    update(&mut c, 2).unwrap();
    update(&mut c, 2).unwrap();
    c.unwatch(1).unwrap();
    assert!(c.unwatch(1).is_err(), "already ended");
    assert_eq!(watches_open(&socket), 1);
    g.set(5);
    let (watch, _, _) = update(&mut c, 2).unwrap();
    assert_eq!(watch, 2, "only the one left");
    drop(c);
    eventually("closing the connection ends its watches", || {
        watches_open(&socket) == 0
    });
}

#[test]
fn what_the_daemon_refuses_it_says_with_the_watch_number() {
    let (_dir, socket) = start(Gauge::new(1), Reload::default());
    let mut c = connect(&socket);
    c.watch(1, ids(&["g"]), None).unwrap();
    let err = c.watch(1, ids(&["g"]), None).unwrap_err();
    assert_eq!(
        err.to_string(),
        "watch 1 is already open on this connection"
    );
    c.send(&Request::Watch {
        detail: false,
        id: 99,
        watch: 7,
        items: None,
        query: None,
        interval_ms: None,
    })
    .unwrap();
    loop {
        if let Response::Error {
            id: Some(99),
            watch,
            message,
            ..
        } = c.recv().unwrap()
        {
            assert_eq!(watch, Some(7));
            assert!(message.contains("exactly one"), "{message}");
            break;
        }
    }
    // The 64th is the last: the limit is an error, not silence.
    for n in 10..(10 + 63) {
        c.watch(n, ids(&["g"]), Some(60_000)).unwrap();
    }
    let err = c.watch(500, ids(&["g"]), None).unwrap_err();
    assert!(err.to_string().contains("64"), "{err}");
}

#[test]
fn a_watch_that_cannot_be_asked_ends_with_an_error_and_frees_its_number() {
    let (_dir, socket) = start(Gauge::new(1), Reload::default());
    let mut c = connect(&socket);
    let q = WatchQuery {
        text: String::new(),
        domain: None,
        scope: Some("nowhere".into()),
        relation: None,
        order: Order::Stable,
        literal: false,
    };
    c.watch(2, Watch::Query(q), None).unwrap();
    loop {
        if let Response::Error {
            watch: Some(2),
            id: None,
            message,
            ..
        } = c.recv().unwrap()
        {
            assert!(message.contains("nowhere"), "{message}");
            break;
        }
    }
    eventually("the number is free", || {
        c.watch(2, ids(&["g"]), None).is_ok()
    });
}

#[test]
fn a_connection_with_watches_is_told_it_is_alive_when_nothing_else_is_sent() {
    let (_dir, socket) = start(Gauge::new(1), Reload::default());
    let mut c = connect(&socket);
    c.watch(1, ids(&["g"]), None).unwrap();
    update(&mut c, 2).unwrap();
    let quiet_since = Instant::now();
    loop {
        if matches!(c.recv().unwrap(), Response::Alive) {
            break;
        }
    }
    let waited = quiet_since.elapsed();
    assert!(
        waited >= Duration::from_millis(1500) && waited < Duration::from_millis(3500),
        "{waited:?}"
    );
}

#[test]
fn a_connection_without_watches_gets_no_alive() {
    let (_dir, socket) = start(Gauge::new(1), Reload::default());
    let mut c = connect(&socket);
    c.set_silence(Duration::from_millis(2600)).unwrap();
    let err = c.recv().unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        "{err}"
    );
}

#[test]
fn a_reload_makes_every_watch_look_again_and_ends_none() {
    let old = Gauge::new(1);
    let new = Gauge::new(42);
    let swap = Mutex::new(Some(Arc::clone(&new)));
    let reload = Reload {
        rebuild: Some(Box::new(move || {
            let p = swap.lock().unwrap().clone().unwrap();
            Registry::new().provider(p)
        })),
        problem: None,
    };
    let (_dir, socket) = start(old, reload);
    let mut c = connect(&socket);
    c.watch(1, ids(&["g"]), Some(100)).unwrap();
    assert_eq!(update(&mut c, 2).unwrap().2, ["1"]);
    let mut other = connect(&socket);
    other.reload().unwrap().unwrap();
    assert_eq!(
        update(&mut c, 3).unwrap().2,
        ["42"],
        "what the new setup says"
    );
    assert_eq!(watches_open(&socket), 1);
    // And the new provider's bell works.
    new.set(43);
    assert_eq!(update(&mut c, 3).unwrap().2, ["43"]);
}
