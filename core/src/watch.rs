//! Watches: a question the daemon keeps asking, and tells you when the answer
//! changes.
//!
//! A *watch* has a [`Target`] (some ids, or a query), an interval, and a place
//! to send what it finds. The [`Hub`] runs it:
//!
//! - One thread per watch. It waits until something may have changed *and* the
//!   interval since its last look has passed, asks the engine ([`Engine::read`]),
//!   compares the answer with what it last reported, and sends the difference
//!   ([`Update`]) if there is one. A slow or blocked provider stalls only the
//!   watch that asked it. One thread each is fine at [`MAX_WATCHES`]; more would
//!   need a scheduler first.
//! - What "may have changed" means comes from the providers (see [`Live`]): a
//!   pushed one rings its [`Bell`]; a sampled one is sampled by the hub, once per
//!   period for *all* its watches together, by a thread that exists only while
//!   some watch needs it; a static one never says so.
//! - Several rings or samples within an interval make one look. A look that
//!   finds nothing new sends nothing.
//!
//! The hub knows nothing of sockets: a watch's messages go to a closure.

use crate::engine::{Engine, Reading, Target};
use crate::model::Item;
use crate::plugin::{Bell, Cancel, Live};
use crate::rank::Rank;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// The shortest interval a watch may ask for.
pub const MIN_INTERVAL: Duration = Duration::from_millis(100);
/// The most watches one hub keeps.
pub const MAX_WATCHES: usize = 256;

/// An item that is new, or whose value (or rank) changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub item: Item,
    /// For a query watch ordered by rank; else `None`.
    pub rank: Option<Rank>,
}

/// What changed since the last message. The first one (`seq` 1) is the whole
/// baseline: everything there is, as changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub seq: u64,
    pub changed: Vec<Changed>,
    /// Ids that were there and are not any more; in the baseline, ids asked for
    /// that nothing knows.
    pub removed: Vec<String>,
    /// For a query watch: the ids in list order, when membership or order changed.
    pub order: Option<Vec<String>>,
    /// A query's list is cut short.
    pub partial: bool,
}

/// What a watch sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Update(Update),
    /// The question can no longer be asked (an unknown scope). The watch is over.
    Failed(String),
}

/// What a watch last reported, to say what is different now.
struct Seen {
    query: bool,
    with_rank: bool,
    seq: u64,
    present: HashMap<String, (Item, Option<Rank>)>,
    order: Vec<String>,
    partial: bool,
}

impl Seen {
    fn new(target: &Target) -> Self {
        let (query, with_rank) = match target {
            Target::Items(_) | Target::Detail(_) => (false, false),
            Target::Query(q) => (true, q.order == crate::rank::Order::Ranked),
        };
        Seen {
            query,
            with_rank,
            seq: 0,
            present: HashMap::new(),
            order: Vec::new(),
            partial: false,
        }
    }

    fn diff(&mut self, reading: Reading) -> Option<Update> {
        let mut changed = Vec::new();
        let mut order = Vec::with_capacity(reading.items.len());
        let mut now: HashMap<String, (Item, Option<Rank>)> =
            HashMap::with_capacity(reading.items.len());
        for (n, item) in reading.items.into_iter().enumerate() {
            let rank = if self.with_rank {
                reading.ranks.get(n).cloned()
            } else {
                None
            };
            let same = self
                .present
                .get(&item.id)
                .is_some_and(|(i, k)| *i == item && *k == rank);
            if !same {
                changed.push(Changed {
                    item: item.clone(),
                    rank: rank.clone(),
                });
            }
            order.push(item.id.clone());
            now.insert(item.id.clone(), (item, rank));
        }
        let mut removed: Vec<String> = self
            .order
            .iter()
            .filter(|id| !now.contains_key(*id))
            .cloned()
            .collect();
        let baseline = self.seq == 0;
        if baseline {
            for id in reading.missing {
                if !removed.contains(&id) {
                    removed.push(id);
                }
            }
        }
        let reordered = self.query && (baseline || order != self.order);
        let partial_changed = baseline || reading.partial != self.partial;
        if !(baseline || !changed.is_empty() || !removed.is_empty() || reordered || partial_changed)
        {
            return None;
        }
        self.seq += 1;
        let update = Update {
            seq: self.seq,
            changed,
            removed,
            order: reordered.then(|| order.clone()),
            partial: reading.partial,
        };
        self.present = now;
        self.order = order;
        self.partial = reading.partial;
        Some(update)
    }
}

struct Cell {
    st: Mutex<CellState>,
    cv: Condvar,
}

struct CellState {
    dirty: bool,
    cancelled: bool,
}

impl Cell {
    fn poke(&self) {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
        self.cv.notify_all();
    }
}

#[derive(Default)]
struct State {
    next: u64,
    watches: HashMap<u64, Arc<Cell>>,
    /// Which watches to poke when a pushed provider rings.
    pushers: HashMap<String, HashSet<u64>>,
    samplers: HashMap<String, Sampler>,
}

/// The shared sampling of one provider while some watch needs it.
struct Sampler {
    /// Per watch: its interval, and the shortest period the provider allows.
    subs: HashMap<u64, (Duration, Duration)>,
    last: Instant,
    /// Still to take the quick second reading that makes a first window.
    first: bool,
}

impl Sampler {
    /// The provider's floor, and the fastest watcher's interval above it.
    fn floor(&self) -> Duration {
        self.subs.values().map(|s| s.1).max().unwrap_or_default()
    }

    fn period(&self) -> Duration {
        let fastest = self.subs.values().map(|s| s.0).min().unwrap_or_default();
        fastest.max(self.floor())
    }
}

struct Core {
    engine: Box<dyn Fn() -> Arc<Engine> + Send + Sync>,
    state: Mutex<State>,
    /// Wakes sampler threads when their subscribers change.
    tick: Condvar,
    threads: AtomicUsize,
}

/// Counts a thread for as long as the guard lives.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(n: &'a AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::SeqCst);
        Counted(n)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Core {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pushed provider rang: poke the watches that depend on it.
    fn ring(&self, provider: &str) {
        let cells: Vec<Arc<Cell>> = {
            let state = self.state();
            state
                .pushers
                .get(provider)
                .into_iter()
                .flatten()
                .filter_map(|id| state.watches.get(id).cloned())
                .collect()
        };
        for cell in cells {
            cell.poke();
        }
    }

    /// Say what a watch depends on now: wire it to pushers and samplers, start
    /// (and prime, with a first reading) a sampler that was not running.
    fn register(
        self: &Arc<Self>,
        id: u64,
        interval: Duration,
        deps: &[(String, Live)],
        engine: &Engine,
    ) {
        let mut start = Vec::new();
        {
            let mut state = self.state();
            for set in state.pushers.values_mut() {
                set.remove(&id);
            }
            for sampler in state.samplers.values_mut() {
                sampler.subs.remove(&id);
            }
            if !state.watches.contains_key(&id) {
                return;
            }
            for (name, live) in deps {
                match *live {
                    Live::Static => {}
                    Live::Pushed => {
                        state.pushers.entry(name.clone()).or_default().insert(id);
                    }
                    Live::Sampled { every } => {
                        let sampler = state.samplers.entry(name.clone()).or_insert_with(|| {
                            start.push(name.clone());
                            Sampler {
                                subs: HashMap::new(),
                                last: Instant::now(),
                                first: true,
                            }
                        });
                        sampler.subs.insert(id, (interval, every));
                    }
                }
            }
        }
        // The first reading, taken before the watch looks, so the second one
        // (a moment later) completes a window.
        for name in &start {
            engine.sample(name);
        }
        for name in start {
            let core = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name(format!("manifold-sample-{name}"))
                .spawn(move || core.sample_loop(&name));
            if spawned.is_err() {
                // No thread: the watch still works, it just is not refreshed.
            }
        }
        self.tick.notify_all();
    }

    /// Sample one provider for as long as some watch needs it.
    fn sample_loop(&self, name: &str) {
        let _count = Counted::new(&self.threads);
        let mut state = self.state();
        loop {
            let Some(sampler) = state.samplers.get(name) else {
                return;
            };
            if sampler.subs.is_empty() {
                state.samplers.remove(name);
                return;
            }
            // The second reading comes as soon as the provider allows, so a
            // first window exists; after that, as often as the fastest watcher.
            let wait = if sampler.first {
                sampler.floor()
            } else {
                sampler.period()
            };
            let due = sampler.last + wait;
            let now = Instant::now();
            if now < due {
                state = self
                    .tick
                    .wait_timeout(state, due - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            let sampler = state.samplers.get_mut(name).expect("checked above");
            sampler.last = now;
            sampler.first = false;
            let ids: Vec<u64> = sampler.subs.keys().copied().collect();
            let cells: Vec<Arc<Cell>> = ids
                .iter()
                .filter_map(|id| state.watches.get(id).cloned())
                .collect();
            drop(state);
            (self.engine)().sample(name);
            for cell in cells {
                cell.poke();
            }
            state = self.state();
        }
    }

    /// Take a watch out of every table; its thread ends when it wakes.
    fn remove(&self, id: u64) {
        let cell = {
            let mut state = self.state();
            for set in state.pushers.values_mut() {
                set.remove(&id);
            }
            for sampler in state.samplers.values_mut() {
                sampler.subs.remove(&id);
            }
            state.watches.remove(&id)
        };
        self.tick.notify_all();
        if let Some(cell) = cell {
            cell.st.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
            cell.cv.notify_all();
        }
    }
}

/// Runs watches. Cheap to clone.
#[derive(Clone)]
pub struct Hub {
    core: Arc<Core>,
}

/// A running watch. Dropping it ends the watch (and cancels a look in progress).
pub struct WatchHandle {
    core: Arc<Core>,
    id: u64,
    cancel: Cancel,
    interval: Duration,
}

impl WatchHandle {
    /// The interval the watch is run at (the one asked for, not below
    /// [`MIN_INTERVAL`]).
    pub fn interval(&self) -> Duration {
        self.interval
    }
}

impl WatchHandle {
    /// Whether the watch has ended by itself (its listener went away, or its
    /// question failed) rather than by being dropped.
    pub fn finished(&self) -> bool {
        !self.core.state().watches.contains_key(&self.id)
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.core.remove(self.id);
    }
}

impl Hub {
    /// `engine` gives the engine in force each time a watch looks, so a reload
    /// changes what watches see without ending them.
    pub fn new(engine: impl Fn() -> Arc<Engine> + Send + Sync + 'static) -> Self {
        Hub {
            core: Arc::new(Core {
                engine: Box::new(engine),
                state: Mutex::new(State::default()),
                tick: Condvar::new(),
                threads: AtomicUsize::new(0),
            }),
        }
    }

    /// The bell for the provider called `name`.
    pub fn bell(&self, name: &str) -> Bell {
        let core: Weak<Core> = Arc::downgrade(&self.core);
        let name = name.to_string();
        Bell::new(move || {
            if let Some(core) = core.upgrade() {
                core.ring(&name);
            }
        })
    }

    /// Give the providers of `engine` their bells. Done each time an engine is
    /// installed (start and reload).
    pub fn attach(&self, engine: &Engine) {
        engine.attach_bells(&|name| self.bell(name));
        engine.attach_detail_bell(self.bell(crate::engine::DETAIL_BELL));
    }

    /// An engine was installed: every watch looks again.
    pub fn reloaded(&self) {
        let cells: Vec<Arc<Cell>> = self.core.state().watches.values().cloned().collect();
        for cell in cells {
            cell.poke();
        }
    }

    /// Watches running now.
    pub fn watches(&self) -> usize {
        self.core.state().watches.len()
    }

    /// Threads the hub has running (watch threads and samplers); zero when it
    /// has nothing to do.
    pub fn threads(&self) -> usize {
        self.core.threads.load(Ordering::SeqCst)
    }

    /// Start a watch. `send` gets each message; if it returns `false` (nobody
    /// is listening) the watch ends. The first message comes at once.
    pub fn watch(
        &self,
        target: Target,
        interval: Duration,
        mut send: impl FnMut(Event) -> bool + Send + 'static,
    ) -> Result<WatchHandle, String> {
        let interval = interval.max(MIN_INTERVAL);
        let cell = Arc::new(Cell {
            st: Mutex::new(CellState {
                dirty: true,
                cancelled: false,
            }),
            cv: Condvar::new(),
        });
        let id = {
            let mut state = self.core.state();
            if state.watches.len() >= MAX_WATCHES {
                return Err(format!("too many watches (the limit is {MAX_WATCHES})"));
            }
            state.next += 1;
            let id = state.next;
            state.watches.insert(id, Arc::clone(&cell));
            id
        };
        let cancel = Cancel::new();
        let core = Arc::clone(&self.core);
        let thread_cancel = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("manifold-watch".into())
            .spawn(move || {
                let _count = Counted::new(&core.threads);
                let ended = Ender { core: &core, id };
                run(
                    &core,
                    id,
                    &cell,
                    &target,
                    interval,
                    &thread_cancel,
                    &mut send,
                );
                drop(ended);
            });
        if let Err(e) = spawned {
            self.core.remove(id);
            return Err(format!("cannot start a watch: {e}"));
        }
        Ok(WatchHandle {
            core: Arc::clone(&self.core),
            id,
            cancel,
            interval,
        })
    }
}

/// Takes the watch out of the tables when its thread ends, however it ends.
struct Ender<'a> {
    core: &'a Arc<Core>,
    id: u64,
}

impl Drop for Ender<'_> {
    fn drop(&mut self) {
        self.core.remove(self.id);
    }
}

/// The life of one watch.
fn run(
    core: &Arc<Core>,
    id: u64,
    cell: &Cell,
    target: &Target,
    interval: Duration,
    cancel: &Cancel,
    send: &mut dyn FnMut(Event) -> bool,
) {
    let mut seen = Seen::new(target);
    let mut last_look: Option<Instant> = None;
    loop {
        {
            let mut st = cell.st.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.cancelled {
                    return;
                }
                if !st.dirty {
                    st = cell.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let due =
                    last_look.map_or(Duration::ZERO, |t| interval.saturating_sub(t.elapsed()));
                if due.is_zero() {
                    break;
                }
                st = cell
                    .cv
                    .wait_timeout(st, due)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            st.dirty = false;
        }
        last_look = Some(Instant::now());
        let engine = (core.engine)();
        // Wired up before the look, so a ring during it is not lost.
        core.register(id, interval, &engine.liveness(target), &engine);
        let reading = engine.read(target, cancel);
        if cancel.is_cancelled() {
            return;
        }
        if let Some(error) = reading.error.clone() {
            send(Event::Failed(error));
            return;
        }
        if let Some(update) = seen.diff(reading)
            && !send(Event::Update(update))
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::WatchQuery;
    use crate::rank::Order;

    fn item(id: &str, label: &str) -> Item {
        Item::new(id, "things", "thing", label)
    }

    fn reading(items: Vec<Item>) -> Reading {
        Reading {
            items,
            ..Default::default()
        }
    }

    fn ids_seen() -> Seen {
        Seen::new(&Target::Items(vec![]))
    }

    #[test]
    fn the_first_message_is_the_baseline_and_says_what_is_missing() {
        let mut seen = ids_seen();
        let mut r = reading(vec![item("a", "A")]);
        r.missing = vec!["gone".into()];
        let u = seen.diff(r).unwrap();
        assert_eq!(u.seq, 1);
        assert_eq!(u.changed.len(), 1);
        assert_eq!(u.removed, ["gone"]);
        assert_eq!(u.order, None, "ids have no order of their own");
    }

    #[test]
    fn only_a_difference_is_sent_and_a_removed_id_is_said_once() {
        let mut seen = ids_seen();
        seen.diff(reading(vec![item("a", "A"), item("b", "B")]));
        assert!(
            seen.diff(reading(vec![item("a", "A"), item("b", "B")]))
                .is_none()
        );
        let u = seen
            .diff(reading(vec![item("a", "A2"), item("b", "B")]))
            .unwrap();
        assert_eq!((u.seq, u.changed.len(), u.removed.len()), (2, 1, 0));
        assert_eq!(u.changed[0].item.label, "A2");
        let mut gone = reading(vec![item("a", "A2")]);
        gone.missing = vec!["b".into()];
        let u = seen.diff(gone.clone()).unwrap();
        assert_eq!(u.removed, ["b"]);
        assert!(seen.diff(gone).is_none(), "already said");
        let back = seen
            .diff(reading(vec![item("a", "A2"), item("b", "B")]))
            .unwrap();
        assert_eq!(back.changed.len(), 1, "it came back: changed");
    }

    #[test]
    fn a_query_reports_order_and_leaves() {
        let q = |order| {
            Seen::new(&Target::Query(WatchQuery {
                text: String::new(),
                domain: None,
                scope: None,
                relation: None,
                order,
                literal: false,
            }))
        };
        let mut seen = q(Order::Stable);
        let u = seen
            .diff(reading(vec![item("a", "A"), item("b", "B")]))
            .unwrap();
        assert_eq!(
            u.order.as_deref(),
            Some(&["a".to_string(), "b".to_string()][..])
        );
        let u = seen
            .diff(reading(vec![item("b", "B"), item("a", "A")]))
            .unwrap();
        assert!(u.changed.is_empty(), "no value changed");
        assert_eq!(u.order.unwrap(), ["b", "a"]);
        let u = seen.diff(reading(vec![item("b", "B")])).unwrap();
        assert_eq!(u.removed, ["a"]);
        assert!(seen.diff(reading(vec![item("b", "B")])).is_none());
    }
}
