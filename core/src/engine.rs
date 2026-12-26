//! The coordinator: runs queries and actions over whatever is registered.
//! It holds no domain logic; every decision comes from a provider, adapter
//! or integrator.

use crate::model::{Action, Context, Item, Relation};
use crate::plugin::{
    Answer, Bell, Cached, Cancel, Describer, Filter, Live, Outcome, Provider, Query, Registry,
    RelationSpec, Sink, Sketch, Watching, id_clash,
};
use crate::protocol::{Check, Component, ScopeRef};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::rank::{Candidate, Order, Rank, Ranked, Rating, Scorer, compare, use_points_f};

/// Of two declarations, the one that makes the core look more often: a
/// sampled one (the shorter `every` wins) beats a pushed one beats static.
fn stronger(a: Live, b: Live) -> Live {
    match (a, b) {
        (Live::Sampled { every: x }, Live::Sampled { every: y }) => {
            Live::Sampled { every: x.min(y) }
        }
        (s @ Live::Sampled { .. }, _) | (_, s @ Live::Sampled { .. }) => s,
        (Live::Pushed, _) | (_, Live::Pushed) => Live::Pushed,
        _ => Live::Static,
    }
}

pub struct Engine {
    registry: Registry,
    /// Action conflicts met while answering queries, for `doctor`.
    problems: std::sync::Mutex<std::collections::BTreeSet<String>>,
    /// The detail tier's jobs: how many run, how many wait, which are under way.
    detail: Arc<DetailJobs>,
}

/// At most this many detail jobs run at once...
pub const DETAIL_RUNNING: usize = 4;
/// ...and this many wait; one more is refused ("busy"), not queued without end.
pub const DETAIL_QUEUED: usize = 8;
/// The name detail's bell is rung under (not a provider's name): a watch on
/// an item's detail depends on it.
pub const DETAIL_BELL: &str = "detail";

#[derive(Default)]
struct DetailJobs {
    counts: std::sync::Mutex<(usize, usize)>,
    changed: std::sync::Condvar,
    /// Items whose detail is being read now: one job per item.
    under_way: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Rung when a job has read something: the watches on detail look again.
    bell: std::sync::Mutex<Option<Bell>>,
}

/// A running slot; freed when dropped.
struct Slot<'a>(&'a DetailJobs);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut counts = self.0.counts.lock().unwrap_or_else(|e| e.into_inner());
        counts.0 -= 1;
        self.0.changed.notify_all();
    }
}

impl DetailJobs {
    /// Wait for a running slot: at once if one is free, in the queue if it has
    /// room, else an error. A cancel while waiting leaves the queue.
    fn enter(&self, cancel: &Cancel) -> Result<Slot<'_>, String> {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if counts.0 < DETAIL_RUNNING {
            counts.0 += 1;
            return Ok(Slot(self));
        }
        if counts.1 >= DETAIL_QUEUED {
            return Err(format!(
                "detail is busy ({DETAIL_RUNNING} reading, {DETAIL_QUEUED} waiting): try again"
            ));
        }
        counts.1 += 1;
        loop {
            counts = self
                .changed
                .wait_timeout(counts, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if cancel.is_cancelled() {
                counts.1 -= 1;
                return Err("cancelled".into());
            }
            if counts.0 < DETAIL_RUNNING {
                counts.1 -= 1;
                counts.0 += 1;
                return Ok(Slot(self));
            }
        }
    }

    fn ring(&self) {
        let bell = self.bell.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(bell) = bell {
            bell.ring();
        }
    }
}

/// How a query ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOutcome {
    /// More existed than was returned (the search was cut short).
    pub partial: bool,
    /// For a scoped query: the id of the scope's parent, if there is one.
    pub parent: Option<String>,
    /// For a scoped query (sent so, or made so by a prefix): the scope item.
    pub scope: Option<ScopeRef>,
    /// Set when the query could not be asked at all (the scope is unknown or
    /// ambiguous). The message names the scope; there are no results.
    pub error: Option<String>,
}

/// The first snapshot of a query goes out when every provider has answered,
/// or after this long, whichever is first (a quick query is one stable list).
pub const FIRST_SNAPSHOT: Duration = Duration::from_millis(60);
/// Later snapshots of a slow query go out at most this often.
pub const SNAPSHOT_EVERY: Duration = Duration::from_millis(100);
/// How many of the most-used ids a ranked search asks providers to describe.
pub const RESCUE_LIMIT: usize = 200;

/// The most results one query keeps (the rest are cut, and the query is partial).
pub const MAX_RESULTS: usize = 5000;

/// What a watch asks, again and again (see [`Engine::read`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// These items, by id, in this order.
    Items(Vec<String>),
    /// A query: the same fields as a `query` request.
    Query(WatchQuery),
    /// One item with its detail, as it becomes known: the listed item at
    /// once, then again when the detail has been read.
    Detail(String),
}

/// The fields of a query that a watch repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchQuery {
    pub text: String,
    pub domain: Option<String>,
    pub scope: Option<String>,
    pub relation: Option<String>,
    pub order: Order,
    pub literal: bool,
}

/// One answer to a [`Target`]: what is there now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    /// The items found, with their actions: for a query the whole ranked list,
    /// for ids in the order asked.
    pub items: Vec<Item>,
    /// In step with `items` for a query; empty for ids.
    pub ranks: Vec<Rank>,
    /// Ids asked for that no provider knows (ids only).
    pub missing: Vec<String>,
    /// A query's list was cut short.
    pub partial: bool,
    /// The question could not be asked or answered (an unknown scope, an id two
    /// providers claim). A watch with an error is over.
    pub error: Option<String>,
}

/// The whole ranked list at one moment: `items` and `ranks` run in parallel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub items: Vec<Item>,
    pub ranks: Vec<Rank>,
}

/// Send the list when it is due, whether or not a batch has just arrived: a
/// slow provider must not keep what the others found waiting. Sleeps until the
/// next snapshot is due (or, with nothing to send, until a batch is merged),
/// and returns as soon as `finished` is set and `wake` notified, not at the next
/// tick of a poll.
fn send_when_due(
    list: &std::sync::Mutex<Merged<'_>>,
    wake: &std::sync::Condvar,
    finished: &std::sync::atomic::AtomicBool,
    cancel: &Cancel,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut list_guard = list.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        // Checked with the lock held: whoever sets `finished` then takes the
        // lock to notify cannot slip in between this check and the wait.
        if finished.load(SeqCst) || cancel.is_cancelled() {
            return;
        }
        match list_guard.until_due() {
            Some(left) if left.is_zero() => list_guard.send_if_due(),
            Some(left) => {
                list_guard = wake
                    .wait_timeout(list_guard, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            None => {
                list_guard = wake.wait(list_guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

/// Says the providers are done, and wakes the sender, however the query ends
/// (a panic included, which would otherwise leave the sender waiting).
struct Finish<'a, 'b> {
    list: &'a std::sync::Mutex<Merged<'b>>,
    wake: &'a std::sync::Condvar,
    finished: &'a std::sync::atomic::AtomicBool,
}

impl Drop for Finish<'_, '_> {
    fn drop(&mut self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _held = self.list.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_all();
    }
}

/// The list being built, and when to tell the client about it.
struct Merged<'a> {
    ranked: Vec<Ranked>,
    emit: &'a (dyn Fn(Snapshot) + Sync),
    started: Instant,
    last_sent: Option<Instant>,
    /// What was last sent, to see whether anything changed: the whole item (its
    /// actions too) and its rank, not only which ids are there.
    sent: Vec<(Item, Rank)>,
    dirty: bool,
    cut: bool,
}

impl<'a> Merged<'a> {
    fn new(emit: &'a (dyn Fn(Snapshot) + Sync)) -> Self {
        Merged {
            ranked: Vec::new(),
            emit,
            started: Instant::now(),
            last_sent: None,
            sent: Vec::new(),
            dirty: false,
            cut: false,
        }
    }

    /// Add a batch and order the whole list once; decorate what stays in it.
    ///
    /// An offer of an id the list already has *replaces* that row (the later
    /// offer is the truth), so an id is never in the list twice. A replaced
    /// row is decorated again unless its value is the one already decorated.
    fn merge(
        &mut self,
        batch: Vec<Ranked>,
        scoped: bool,
        by: Order,
        mut decorate: impl FnMut(&mut Item),
    ) {
        if batch.is_empty() {
            return;
        }
        // Later offers win, also inside one batch.
        let mut at: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(batch.len());
        let mut repeats = false;
        for (n, r) in batch.iter().enumerate() {
            repeats |= at.insert(r.item.id.as_str(), n).is_some();
        }
        let mut incoming: Vec<Ranked> = if repeats {
            let keep: std::collections::HashSet<usize> = at.values().copied().collect();
            batch
                .into_iter()
                .enumerate()
                .filter_map(|(n, r)| keep.contains(&n).then_some(r))
                .collect()
        } else {
            batch
        };
        // Rows already in the list that this batch replaces.
        let mut replaced: std::collections::HashMap<String, Item> = Default::default();
        if !self.ranked.is_empty() {
            let ids: std::collections::HashSet<&str> =
                incoming.iter().map(|r| r.item.id.as_str()).collect();
            let old = std::mem::take(&mut self.ranked);
            for r in old {
                if ids.contains(r.item.id.as_str()) {
                    replaced.insert(r.item.id.clone(), r.item);
                } else {
                    self.ranked.push(r);
                }
            }
        }
        for r in &mut incoming {
            if let Some(old) = replaced.remove(&r.item.id)
                && old.same_value(&r.item)
            {
                r.item.actions = old.actions;
                r.decorated = true;
            }
        }
        self.ranked.extend(incoming);
        self.ranked.sort_by(|a, b| compare(by, a, b, scoped));
        if self.ranked.len() > MAX_RESULTS {
            self.ranked.truncate(MAX_RESULTS);
            self.cut = true;
        }
        for r in &mut self.ranked {
            if !r.decorated {
                decorate(&mut r.item);
                r.decorated = true;
            }
        }
        self.dirty = true;
    }

    /// How long until a changed list may be sent: `None` when nothing is
    /// waiting to be sent, zero when it is due now.
    fn until_due(&self) -> Option<Duration> {
        if !self.dirty {
            return None;
        }
        Some(match self.last_sent {
            None => FIRST_SNAPSHOT.saturating_sub(self.started.elapsed()),
            Some(at) => SNAPSHOT_EVERY.saturating_sub(at.elapsed()),
        })
    }

    fn send_if_due(&mut self) {
        let due = match self.last_sent {
            None => self.started.elapsed() >= FIRST_SNAPSHOT,
            Some(at) => at.elapsed() >= SNAPSHOT_EVERY,
        };
        if self.dirty && due {
            self.send_now();
        }
    }

    /// Send the list if it differs from what the client has.
    fn send_now(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let unchanged = self.ranked.len() == self.sent.len()
            && self
                .ranked
                .iter()
                .zip(&self.sent)
                .all(|(r, (item, rank))| r.item == *item && r.rank == *rank);
        if unchanged {
            return;
        }
        self.last_sent = Some(Instant::now());
        let items: Vec<Item> = self.ranked.iter().map(|r| r.item.clone()).collect();
        let ranks: Vec<Rank> = self.ranked.iter().map(|r| r.rank.clone()).collect();
        self.sent = items.iter().cloned().zip(ranks.iter().cloned()).collect();
        (self.emit)(Snapshot { items, ranks });
    }
}

impl Engine {
    pub fn new(registry: Registry) -> Self {
        Engine {
            registry,
            problems: Default::default(),
            detail: Default::default(),
        }
    }

    /// The bell rung when a background detail read finishes (see
    /// [`item_with_known_detail`](Self::item_with_known_detail)).
    pub fn attach_detail_bell(&self, bell: Bell) {
        *self.detail.bell.lock().unwrap_or_else(|e| e.into_inner()) = Some(bell);
    }

    /// [`item_cancellable`](Self::item_cancellable) with the detail tier read
    /// now: waits for a free slot (see [`DETAIL_RUNNING`]), reads, and returns
    /// the item with what describers found in content.
    pub fn item_detailed(&self, id: &str, cancel: &Cancel) -> Result<Option<Item>, String> {
        let Some(mut item) = self.item_cancellable(id, cancel)? else {
            return Ok(None);
        };
        let _slot = self.detail.enter(cancel)?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        self.add_detail(&mut item, Some(cancel))?;
        Ok(Some(item))
    }

    /// The item with whatever detail is already known, never waiting for a
    /// read. What is not known starts to be read in the background (once per
    /// item, within the job limits) and the detail bell rings when it lands, so
    /// a watch asks again and finds it.
    pub fn item_with_known_detail(
        &self,
        id: &str,
        cancel: &Cancel,
    ) -> Result<Option<Item>, String> {
        let Some(mut item) = self.item_cancellable(id, cancel)? else {
            return Ok(None);
        };
        if self.add_detail(&mut item, None)? {
            self.read_detail_later(&item, cancel);
        }
        Ok(Some(item))
    }

    fn read_detail_later(&self, item: &Item, cancel: &Cancel) {
        let wanting: Vec<Arc<dyn Describer>> = self
            .registry
            .describers
            .iter()
            .filter(|d| matches!(d.cached_detail(item), Cached::Missing))
            .cloned()
            .collect();
        {
            let mut busy = self
                .detail
                .under_way
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !busy.insert(item.id.clone()) {
                return;
            }
        }
        let (jobs, item, cancel) = (Arc::clone(&self.detail), item.clone(), cancel.clone());
        let started = std::thread::Builder::new()
            .name("manifold-detail".into())
            .spawn({
                let (jobs, item, cancel) = (Arc::clone(&jobs), item.clone(), cancel.clone());
                move || {
                    if let Ok(slot) = jobs.enter(&cancel) {
                        for d in &wanting {
                            if cancel.is_cancelled() {
                                break;
                            }
                            d.detail(&item, &cancel);
                        }
                        drop(slot);
                    }
                    jobs.under_way
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&item.id);
                    jobs.ring();
                }
            });
        if started.is_err() {
            jobs.under_way
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&item.id);
        }
    }

    /// Fill in an item's actions: what adapters offer, minus anything no
    /// integrator can carry out right now.
    ///
    /// The result does not depend on the order adapters were registered in
    /// (that order only sets how the actions are listed):
    /// - an action may declare `replaces = <id>`: the action with that id is
    ///   dropped and this one takes its place and its default status;
    /// - otherwise two actions with the same id are an error naming both
    ///   adapters, and so are two actions that both say they are the default,
    ///   or two that replace the same one.
    ///
    /// On an error the item is left with no actions.
    pub fn decorate(&self, item: &mut Item) -> Result<(), String> {
        item.actions = Vec::new();
        self.describe(item)?;
        let mut offered: Vec<(&str, Action)> = Vec::new();
        for adapter in &self.registry.adapters {
            for action in adapter.actions(item) {
                if self
                    .registry
                    .integrators
                    .iter()
                    .any(|i| i.can_run(item, &action))
                {
                    offered.push((adapter.name(), action));
                }
            }
        }
        // A replacement replaces something that stays: it cannot replace
        // itself, two actions cannot replace each other, and an action that is
        // replaced cannot itself replace another. Each is a named error rather
        // than an outcome that depends on the order adapters were added in.
        for (adapter, action) in &offered {
            let Some(target) = &action.replaces else {
                continue;
            };
            if *target == action.id
                && offered.iter().filter(|(_, a)| a.id == action.id).count() == 1
            {
                return Err(format!(
                    "item {}: action '{}' (adapter '{adapter}') replaces itself",
                    item.id, action.id
                ));
            }
            for (other_adapter, other) in &offered {
                if other.id != *target || std::ptr::eq(other, action) {
                    continue;
                }
                if other.replaces.as_deref() == Some(action.id.as_str()) {
                    return Err(format!(
                        "item {}: actions '{}' (adapter '{adapter}') and '{}' (adapter '{other_adapter}') replace each other",
                        item.id, action.id, other.id
                    ));
                }
                if let Some(next) = &other.replaces {
                    return Err(format!(
                        "item {}: action '{}' (adapter '{adapter}') replaces '{}' (adapter '{other_adapter}'), which itself replaces '{next}'; a replacement cannot be replaced",
                        item.id, action.id, other.id
                    ));
                }
            }
        }
        // Who replaces whom: `gone[j] = Some(i)` means i replaces j.
        let mut gone: Vec<Option<usize>> = vec![None; offered.len()];
        let mut has_targets = vec![false; offered.len()];
        let mut inherits_default = vec![false; offered.len()];
        for (i, (adapter, action)) in offered.iter().enumerate() {
            let Some(target) = &action.replaces else {
                continue;
            };
            for (j, (_, other)) in offered.iter().enumerate() {
                if j == i || other.id != *target {
                    continue;
                }
                if let Some(k) = gone[j].filter(|k| *k != i) {
                    return Err(format!(
                        "item {}: action '{target}' is replaced by both '{}' (adapter '{}') and '{}' (adapter '{adapter}')",
                        item.id, offered[k].1.id, offered[k].0, action.id
                    ));
                }
                gone[j] = Some(i);
                has_targets[i] = true;
                inherits_default[i] |= other.default;
            }
        }
        let mut actions: Vec<(&str, Action)> = Vec::new();
        let mut placed = vec![false; offered.len()];
        for j in 0..offered.len() {
            let at = match gone[j] {
                Some(i) if !placed[i] => i,
                Some(_) => continue,
                None if has_targets[j] => continue, // placed where its target was
                None => j,
            };
            placed[at] = true;
            let (adapter, mut action) = (offered[at].0, offered[at].1.clone());
            action.default |= inherits_default[at];
            actions.push((adapter, action));
        }
        // A default chosen by configuration settles which action is the
        // default, so two adapters that both declared one are not an error.
        if let Some(o) = self
            .registry
            .default_overrides
            .iter()
            .find(|o| o.domain == item.domain && o.kind == item.kind)
            && actions.iter().any(|(_, a)| a.id == o.action)
        {
            for (_, a) in &mut actions {
                a.default = a.id == o.action;
            }
        }
        for (n, (adapter, action)) in actions.iter().enumerate() {
            if let Some((first, _)) = actions[..n].iter().find(|(_, a)| a.id == action.id) {
                return Err(format!(
                    "item {}: action '{}' is offered by both adapter '{first}' and adapter '{adapter}'; the later one must declare that it replaces it, or use another id",
                    item.id, action.id
                ));
            }
            if action.default
                && let Some((first, other)) = actions[..n].iter().find(|(_, a)| a.default)
            {
                return Err(format!(
                    "item {}: two default actions, '{}' (adapter '{first}') and '{}' (adapter '{adapter}')",
                    item.id, other.id, action.id
                ));
            }
        }
        // An action on a pair takes its second item from a relation some
        // provider answers: the core checks a pair by asking that provider.
        for (adapter, action) in &actions {
            let Some(relation) = &action.with else {
                continue;
            };
            match self
                .registry
                .relations
                .iter()
                .find(|(_, r)| r.name == *relation)
            {
                Some((_, spec)) if spec.answer == Answer::Provider => {}
                Some(_) => {
                    return Err(format!(
                        "item {}: action '{}' (adapter '{adapter}') takes its second item from relation '{relation}', which no provider answers",
                        item.id, action.id
                    ));
                }
                None => {
                    return Err(format!(
                        "item {}: action '{}' (adapter '{adapter}') takes its second item from relation '{relation}', which nothing declares",
                        item.id, action.id
                    ));
                }
            }
        }
        item.actions = actions.into_iter().map(|(_, a)| a).collect();
        Ok(())
    }

    /// Add what describers say about `item` (the listed tier), before adapters
    /// look at it. This is the one place it happens: every path by which an
    /// item leaves the core goes through [`decorate`](Self::decorate), so a
    /// row, `item`, `related`, a watch update and a rescued used item all
    /// carry the same properties.
    ///
    /// Each describer is shown the item as the provider made it. Two of them
    /// (or one and the provider) claiming a property, the icon or a relation
    /// name is an error naming both, and then nothing is added.
    fn describe(&self, item: &mut Item) -> Result<(), String> {
        if self.registry.describers.is_empty() {
            return Ok(());
        }
        let mut added: Vec<(&str, crate::plugin::Described)> = Vec::new();
        for d in &self.registry.describers {
            let said = d.listed(item);
            if !said.is_empty() {
                added.push((d.name(), said));
            }
        }
        apply_described(item, added, "the provider")
    }

    /// Add the detail tier to an item already described: what describers
    /// know without reading (`Compute(None)`), or read now (`Compute(Some)`).
    /// Returns whether some describer has detail that has not been read yet.
    /// The same one-author rule holds against everything on the item.
    fn add_detail(&self, item: &mut Item, compute: Option<&Cancel>) -> Result<bool, String> {
        let mut missing = false;
        let mut added = Vec::new();
        for d in &self.registry.describers {
            let said = match (d.cached_detail(item), compute) {
                (Cached::NotApplicable, _) => continue,
                (Cached::Ready(said), _) => said,
                (Cached::Missing, None) => {
                    missing = true;
                    continue;
                }
                (Cached::Missing, Some(cancel)) => d.detail(item, cancel),
            };
            if !said.is_empty() {
                added.push((d.name(), said));
            }
        }
        apply_described(item, added, "what the item already had")?;
        Ok(missing)
    }

    /// Like [`decorate`](Self::decorate) for results going to a client: a
    /// conflict leaves the item without actions and is remembered for `doctor`.
    fn decorate_or_note(&self, item: &mut Item) {
        let _ = self.decorate_noted(item);
    }

    /// [`decorate`](Self::decorate), remembering a conflict for `doctor`.
    fn decorate_noted(&self, item: &mut Item) -> Result<(), String> {
        self.decorate(item).inspect_err(|problem| {
            self.problems
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(problem.clone());
        })
    }

    /// Rate one batch of candidates: those that do not match the query are
    /// dropped. The batch is not sorted: the merged list is ordered once, when
    /// the batch is merged (see `Merged::merge`).
    pub fn rank(&self, scorer: &mut Scorer, offered: Vec<Candidate>, by: Order) -> Vec<Ranked> {
        let ranked: Vec<Ranked> = offered
            .into_iter()
            .filter_map(|c| {
                let rating = if c.pinned {
                    Rating::NONE
                } else {
                    scorer.rate_candidate(&c)?
                };
                // A stable query reads no use and applies no weight: its order
                // must not depend on how much anything is used.
                let (used, weight) = match by {
                    Order::Ranked => (
                        use_points_f(self.registry.usage.frecency(&c.item.id)),
                        self.registry
                            .weights
                            .get(&c.item.domain)
                            .copied()
                            .unwrap_or(0),
                    ),
                    Order::Stable => (0, 0),
                };
                let rank = Rank::new(c.group, rating, c.depth, used, weight);
                Some(Ranked::new(c, rank))
            })
            .collect();
        ranked
    }

    /// Ask every provider that serves `domain` in turn and keep one merged,
    /// ranked list (see [`rank`](crate::rank)). Each time the list has changed
    /// and it is time (see [`FIRST_SNAPSHOT`] and [`SNAPSHOT_EVERY`]), `emit`
    /// gets the *whole* list, which replaces the one before; when every provider
    /// has answered, a last snapshot goes out if the list changed since the
    /// previous one. With a `scope` (an item id), only providers serving that
    /// item's domain are asked, and the scope's parent is reported.
    ///
    /// A query with a `scope` or a `domain` counts as scoped: explicit groups
    /// order its results. A plain search ignores them.
    pub fn query_ranked(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        cancel: &Cancel,
        emit: &(dyn Fn(Snapshot) + Sync),
    ) -> QueryOutcome {
        self.query_ordered(text, domain, scope, Order::Ranked, cancel, emit)
    }

    /// [`query_ranked`](Self::query_ranked) with the order the query asked for:
    /// `Ranked` (class, score, use, weights) or `Stable` (group when scoped,
    /// then domain, then id; reads no use). The results matched are the same.
    pub fn query_ordered(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        by: Order,
        cancel: &Cancel,
        emit: &(dyn Fn(Snapshot) + Sync),
    ) -> QueryOutcome {
        self.query_text(text, domain, scope, by, true, cancel, emit)
    }

    /// [`query_ordered`](Self::query_ordered), saying whether a prefix at the
    /// start of `text` is expanded (`expand_prefixes`). With `false` the text is
    /// matched as typed: `>echo` is the characters `>echo`, not the commands
    /// prompt. It changes nothing for a query that already has a `scope` or a
    /// `domain`, which never expand a prefix.
    #[allow(clippy::too_many_arguments)]
    pub fn query_text(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        by: Order,
        expand_prefixes: bool,
        cancel: &Cancel,
        emit: &(dyn Fn(Snapshot) + Sync),
    ) -> QueryOutcome {
        self.query_relation(text, domain, scope, None, by, expand_prefixes, cancel, emit)
    }

    /// [`query_text`](Self::query_text) that may follow a relation: with
    /// `relation` set, `scope` is the item it starts from and the answer is
    /// what the relation leads to (a stored one gives its one item; a queried
    /// one is asked of the provider that answers the name). Ranked, capped and
    /// emitted like any query. `domain` then limits the answer, not the start.
    #[allow(clippy::too_many_arguments)]
    pub fn query_relation(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        relation: Option<&str>,
        by: Order,
        expand_prefixes: bool,
        cancel: &Cancel,
        emit: &(dyn Fn(Snapshot) + Sync),
    ) -> QueryOutcome {
        let mut domain = domain.map(String::from);
        let mut parent = None;
        let mut scope_ref = None;
        // A prefix narrows a query that is not already narrowed. The longest
        // match wins, so `>>` beats `>` without depending on any order.
        let mut via_prefix = None;
        let (text, scope) = match (scope, &domain) {
            (None, None) if expand_prefixes => match self.strip_prefix(text) {
                Some((rest, scope, prefix)) => {
                    via_prefix = Some(prefix);
                    (rest, Some(scope))
                }
                None => (text, None),
            },
            _ => (text, scope),
        };
        let mut followed: Option<(RelationSpec, Relation)> = None;
        let mut origin: Option<Arc<Item>> = None;
        if relation.is_some() && scope.is_none() {
            return QueryOutcome {
                error: Some("a relation starts from an item: give the scope".into()),
                ..Default::default()
            };
        }
        if let Some(scope) = scope {
            let item = match self.resolve(scope) {
                Ok(Some(mut item)) => {
                    if relation.is_some() {
                        // Describers add relations: the item is as a client sees it.
                        if let Err(e) = self.decorate_noted(&mut item) {
                            return QueryOutcome {
                                error: Some(e),
                                ..Default::default()
                            };
                        }
                    }
                    item
                }
                Ok(None) => {
                    return QueryOutcome {
                        error: Some(match via_prefix {
                            Some(prefix) => format!(
                                "prefix '{prefix}' is scoped to '{scope}', which no provider knows"
                            ),
                            None => format!("unknown scope '{scope}': no provider knows that item"),
                        }),
                        ..Default::default()
                    };
                }
                Err(e) => {
                    return QueryOutcome {
                        error: Some(format!("invalid scope '{scope}': {e}")),
                        ..Default::default()
                    };
                }
            };
            if let Some(name) = relation {
                match self.find_relation(&item, name) {
                    Ok(found) => {
                        followed = Some(found);
                        origin = Some(Arc::new(item.clone()));
                    }
                    Err(e) => {
                        return QueryOutcome {
                            error: Some(e),
                            ..Default::default()
                        };
                    }
                }
            }
            if let Some(asked) = &domain
                && relation.is_none()
                && *asked != item.domain
            {
                return QueryOutcome {
                    error: Some(format!(
                        "scope '{scope}' is in the {} domain, not '{asked}'",
                        item.domain
                    )),
                    ..Default::default()
                };
            }
            scope_ref = Some(ScopeRef {
                id: item.id.clone(),
                label: item.label.clone(),
            });
            if relation.is_none() {
                domain = Some(item.domain);
                parent = self.registry.providers.iter().find_map(|p| p.parent(scope));
            }
        }
        if let Some((spec, rel)) = &followed
            && spec.answer == Answer::Stored
        {
            return self.follow_stored(rel, scope_ref, by, cancel, emit);
        }
        // A relation answered by a filter: ask the providers of its domain
        // for everything, with the describer's test attached.
        let mut filter: Option<Filter> = None;
        let mut asked_scope = scope;
        if let Some((spec, _)) = &followed
            && let Answer::Filter { domain: target } = &spec.answer
        {
            let Some(origin_item) = origin.as_ref() else {
                return QueryOutcome {
                    error: Some("a relation starts from an item: give the scope".into()),
                    ..Default::default()
                };
            };
            let made = self
                .registry
                .relations
                .iter()
                .find(|(_, r)| r.name == spec.name)
                .and_then(|(owner, _)| self.registry.describers.iter().find(|d| d.name() == owner))
                .and_then(|d| d.filter(origin_item, &spec.name));
            let Some(made) = made else {
                return QueryOutcome {
                    error: Some(format!(
                        "relation '{}' has nothing to follow from {}",
                        spec.name, origin_item.id
                    )),
                    ..Default::default()
                };
            };
            filter = Some(made);
            domain = Some(target.clone());
            asked_scope = None;
            followed = None;
        }
        let answerers: Vec<&str> = match &followed {
            Some((spec, _)) => self
                .registry
                .relations
                .iter()
                .filter(|(_, r)| r.name == spec.name)
                .map(|(owner, _)| owner.as_str())
                .collect(),
            None => Vec::new(),
        };
        let query = Query {
            text: text.into(),
            domain: domain.clone(),
            scope: asked_scope.map(Into::into),
            relation: followed.as_ref().and(relation).map(Into::into),
            origin,
            filter: filter.clone(),
        };
        let mut partial = false;
        let mut failure: Option<String> = None;
        let scoped = query.scope.is_some() || query.domain.is_some();
        let mut scorer = Scorer::new(&query.text);
        let list = std::sync::Mutex::new(Merged::new(emit));
        let finished = std::sync::atomic::AtomicBool::new(false);
        let wake = std::sync::Condvar::new();
        std::thread::scope(|threads| {
            threads.spawn(|| send_when_due(&list, &wake, &finished, cancel));
            let _finish = Finish {
                list: &list,
                wake: &wake,
                finished: &finished,
            };
            for provider in &self.registry.providers {
                if cancel.is_cancelled() {
                    break;
                }
                if followed.is_some() {
                    if !answerers.contains(&provider.name()) {
                        continue;
                    }
                } else if domain.as_deref().is_some_and(|d| !provider.serves(d)) {
                    continue;
                }
                let mut take = |mut offered: Vec<Candidate>| {
                    keep_passing(&mut offered, filter.as_ref());
                    let ranked = self.rank(&mut scorer, offered, by);
                    let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
                    list.merge(ranked, scoped, by, |item| self.decorate_or_note(item));
                    list.send_if_due();
                    // A changed list may now be waiting for its time to come.
                    wake.notify_all();
                };
                let mut sink = Sink::new(&mut take);
                provider.query(&query, cancel, &mut sink);
                partial |= sink.is_partial();
                if let Some(message) = sink.take_failure() {
                    failure.get_or_insert(message);
                }
            }
            // A ranked search of text brings in what you use a lot, even if a
            // provider's shortlist cut it.
            if by == Order::Ranked
                && query.scope.is_none()
                && !query.text.trim().is_empty()
                && !cancel.is_cancelled()
            {
                let mut found = self.rescue(&query, &list);
                keep_passing(&mut found, filter.as_ref());
                if !found.is_empty() {
                    let ranked = self.rank(&mut scorer, found, by);
                    let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
                    list.merge(ranked, scoped, by, |item| self.decorate_or_note(item));
                }
            }
        });
        let mut list = list.into_inner().unwrap_or_else(|e| e.into_inner());
        if !cancel.is_cancelled() {
            list.send_now();
        }
        QueryOutcome {
            partial: partial || list.cut,
            parent,
            scope: scope_ref,
            error: failure,
        }
    }

    /// The relation `name` of `item`, with how it is answered. An error says
    /// which relations the item has.
    fn find_relation(&self, item: &Item, name: &str) -> Result<(RelationSpec, Relation), String> {
        let Some(rel) = item.relations.iter().find(|r| r.name == name) else {
            let has: Vec<&str> = item.relations.iter().map(|r| r.name.as_str()).collect();
            return Err(format!(
                "{} has no relation '{name}' (it has: {})",
                item.id,
                if has.is_empty() {
                    "none".into()
                } else {
                    has.join(", ")
                }
            ));
        };
        let Some((_, spec)) = self.registry.relations.iter().find(|(_, r)| r.name == name) else {
            return Err(format!(
                "relation '{name}' is on {} but nothing declared it",
                item.id
            ));
        };
        Ok((spec.clone(), rel.clone()))
    }

    /// Follow a stored relation: its one item.
    fn follow_stored(
        &self,
        rel: &Relation,
        scope: Option<ScopeRef>,
        by: Order,
        cancel: &Cancel,
        emit: &(dyn Fn(Snapshot) + Sync),
    ) -> QueryOutcome {
        let Some(target) = &rel.target else {
            return QueryOutcome {
                error: Some(format!("relation '{}' has no target", rel.name)),
                ..Default::default()
            };
        };
        let found = match self.resolve(target) {
            Ok(Some(item)) => item,
            Ok(None) => {
                return QueryOutcome {
                    error: Some(format!(
                        "relation '{}' leads to {target}, which no provider knows",
                        rel.name
                    )),
                    ..Default::default()
                };
            }
            Err(e) => {
                return QueryOutcome {
                    error: Some(e),
                    ..Default::default()
                };
            }
        };
        let ranked = self.rank(&mut Scorer::new(""), vec![Candidate::new(found)], by);
        let mut list = Merged::new(emit);
        list.merge(ranked, true, by, |item| self.decorate_or_note(item));
        if !cancel.is_cancelled() {
            list.send_now();
        }
        QueryOutcome {
            scope,
            ..Default::default()
        }
    }

    /// The relations of an item, as a client sees them: name, label, how each
    /// is answered. `Ok(None)` when no provider knows the id.
    pub fn relations_of(
        &self,
        id: &str,
        cancel: &Cancel,
    ) -> Result<Option<Vec<crate::protocol::RelationInfo>>, String> {
        let Some(item) = self.item_cancellable(id, cancel)? else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for rel in &item.relations {
            let (spec, _) = self.find_relation(&item, &rel.name)?;
            out.push(crate::protocol::RelationInfo {
                name: spec.name,
                label: spec.label,
                kind: spec.answer.kind().into(),
            });
        }
        Ok(Some(out))
    }

    /// Give every provider the bell it rings when something it answers may have
    /// changed (see [`Provider::attach`]); `bell_for` makes one per provider name.
    pub fn attach_bells(&self, bell_for: &dyn Fn(&str) -> Bell) {
        for p in &self.registry.providers {
            p.attach(bell_for(p.name()));
        }
    }

    /// Take one fresh reading from the provider called `name` (see
    /// [`Provider::sample`]). A provider that is not registered is ignored.
    pub fn sample(&self, name: &str) {
        if let Some(p) = self.registry.providers.iter().find(|p| p.name() == name) {
            p.sample();
        }
    }

    /// The query a watch's fields mean once a prefix is expanded and a scope
    /// gives its domain: what providers are asked about.
    fn effective_query(&self, q: &WatchQuery) -> Query {
        let (mut text, mut scope, mut domain) =
            (q.text.as_str(), q.scope.clone(), q.domain.clone());
        if scope.is_none()
            && domain.is_none()
            && !q.literal
            && let Some((rest, bound_scope, _)) = self.strip_prefix(&q.text)
        {
            text = rest;
            scope = Some(bound_scope.to_string());
        }
        if let Some(s) = &scope
            && q.relation.is_none()
            && let Ok(Some(item)) = self.resolve(s)
        {
            domain = Some(item.domain);
        }
        // A relation answered by a filter asks the providers of its domain.
        let mut relation = q.relation.clone();
        if let Some(name) = &relation
            && let Some((_, spec)) = self
                .registry
                .relations
                .iter()
                .find(|(_, r)| r.name == *name)
            && let Answer::Filter { domain: target } = &spec.answer
        {
            domain = Some(target.clone());
            scope = None;
            relation = None;
        }
        Query {
            text: text.into(),
            domain,
            scope,
            relation,
            origin: None,
            filter: None,
        }
    }

    /// How what `target` asks about can change by itself: each provider that
    /// says anything but [`Live::Static`], with what it says. Nothing here reads
    /// the world; it only asks providers to declare.
    pub fn liveness(&self, target: &Target) -> Vec<(String, Live)> {
        let mut out = Vec::new();
        let mut add = |p: &Arc<dyn Provider>, live: Live| {
            if live != Live::Static {
                out.push((p.name().to_string(), live));
            }
        };
        match target {
            Target::Items(_) | Target::Detail(_) => {
                let ids: &[String] = match target {
                    Target::Items(ids) => ids,
                    Target::Detail(id) => std::slice::from_ref(id),
                    Target::Query(_) => &[],
                };
                for p in &self.registry.providers {
                    // The strongest thing it says about any of the ids.
                    let mut best = Live::Static;
                    for id in ids {
                        best = stronger(best, p.live(Watching::Item(id)));
                    }
                    add(p, best);
                }
                if matches!(target, Target::Detail(_)) {
                    // Detail lands in the background and rings this.
                    out.push((DETAIL_BELL.to_string(), Live::Pushed));
                }
            }
            Target::Query(q) => {
                let query = self.effective_query(q);
                for p in &self.registry.providers {
                    if query.domain.as_deref().is_none_or(|d| p.serves(d)) {
                        add(p, p.live(Watching::Query(&query)));
                    }
                }
            }
        }
        out
    }

    /// Ask `target` once and say what is there now. This is what a watch
    /// repeats; nothing here is specific to watching.
    pub fn read(&self, target: &Target, cancel: &Cancel) -> Reading {
        match target {
            Target::Items(ids) => {
                let mut reading = Reading::default();
                for id in ids {
                    match self.item(id) {
                        Ok(Some(item)) => reading.items.push(item),
                        Ok(None) => reading.missing.push(id.clone()),
                        Err(e) => {
                            reading.error.get_or_insert(e);
                        }
                    }
                }
                reading
            }
            Target::Detail(id) => {
                let mut reading = Reading::default();
                match self.item_with_known_detail(id, cancel) {
                    Ok(Some(item)) => reading.items.push(item),
                    Ok(None) => reading.missing.push(id.clone()),
                    Err(e) => reading.error = Some(e),
                }
                reading
            }
            Target::Query(q) => {
                let last = std::sync::Mutex::new(Snapshot::default());
                let outcome = self.query_relation(
                    &q.text,
                    q.domain.as_deref(),
                    q.scope.as_deref(),
                    q.relation.as_deref(),
                    q.order,
                    !q.literal,
                    cancel,
                    &|s| *last.lock().unwrap_or_else(|e| e.into_inner()) = s,
                );
                let last = last.into_inner().unwrap_or_else(|e| e.into_inner());
                Reading {
                    items: last.items,
                    ranks: last.ranks,
                    missing: Vec::new(),
                    partial: outcome.partial,
                    error: outcome.error,
                }
            }
        }
    }

    /// [`query_ranked`](Self::query_ranked), collected: the final list, sent
    /// once, as items only.
    pub fn query(
        &self,
        text: &str,
        domain: Option<&str>,
        scope: Option<&str>,
        cancel: &Cancel,
        emit: &mut dyn FnMut(Vec<Item>),
    ) -> QueryOutcome {
        let last = std::sync::Mutex::new(Vec::new());
        let outcome = self.query_ranked(text, domain, scope, cancel, &|s| {
            *last.lock().unwrap_or_else(|e| e.into_inner()) = s.items;
        });
        let last = last.into_inner().unwrap_or_else(|e| e.into_inner());
        if !last.is_empty() {
            emit(last);
        }
        outcome
    }

    /// The most-used ids that are not in the list yet, described by the
    /// providers the query targets (a `domain` limits which are asked, and an
    /// item of another domain is never brought in). A provider that no longer
    /// offers an id describes it as nothing and it is skipped. An id already in
    /// the list is not added again.
    fn rescue(&self, query: &Query, list: &std::sync::Mutex<Merged>) -> Vec<Candidate> {
        let present: std::collections::HashSet<String> = list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ranked
            .iter()
            .map(|r| r.item.id.clone())
            .collect();
        let mut found: Vec<Candidate> = Vec::new();
        for id in self.registry.usage.most_used(RESCUE_LIMIT) {
            if present.contains(&id) {
                continue;
            }
            let described = self
                .registry
                .providers
                .iter()
                .filter(|p| query.domain.as_deref().is_none_or(|d| p.serves(d)))
                .find_map(|p| p.rescue(&id));
            if let Some(c) = described
                && c.item.id == id
                && query.domain.as_deref().is_none_or(|d| c.item.domain == d)
            {
                found.push(c);
            }
        }
        found
    }

    /// If `text` starts with a bound prefix: the rest (one separating space
    /// dropped), the scope it stands for, and the prefix text.
    fn strip_prefix<'t>(&self, text: &'t str) -> Option<(&'t str, &str, &str)> {
        let bound = self
            .registry
            .prefixes
            .iter()
            .filter(|b| !b.text.is_empty() && text.starts_with(&b.text))
            .max_by_key(|b| b.text.len())?;
        let rest = &text[bound.text.len()..];
        Some((
            rest.strip_prefix(' ').unwrap_or(rest),
            &bound.scope,
            &bound.text,
        ))
    }

    /// One item by id, with its actions, as `act` would resolve it. `Ok(None)`
    /// when no provider knows the id; an error when two do.
    pub fn item(&self, id: &str) -> Result<Option<Item>, String> {
        self.item_cancellable(id, &Cancel::new())
    }

    /// [`Engine::item`] for a request that can be abandoned: providers are
    /// asked through [`Provider::lookup`] with `cancel`, and once it is set
    /// the answer is an error nobody reads.
    pub fn item_cancellable(&self, id: &str, cancel: &Cancel) -> Result<Option<Item>, String> {
        let Some(mut item) = self.resolve_with(id, |p| p.lookup(id, cancel))? else {
            return Ok(None);
        };
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        self.decorate_noted(&mut item)?;
        Ok(Some(item))
    }

    /// The prefix table: what is in force, what it was registered as, who
    /// registered it, and whether configuration changed it.
    pub fn prefix_table(&self) -> Vec<crate::protocol::PrefixInfo> {
        self.registry
            .prefixes
            .iter()
            .map(|b| {
                let removed = b.text.is_empty();
                crate::protocol::PrefixInfo {
                    name: b.name.clone(),
                    text: (!removed).then(|| b.text.clone()),
                    default_text: b.default_text.clone(),
                    scope: b.scope.clone(),
                    scope_label: self
                        .registry
                        .providers
                        .iter()
                        .find_map(|p| p.resolve(&b.scope))
                        .map(|i| i.label),
                    provider: b.provider.clone(),
                    source: if b.text == b.default_text {
                        "default"
                    } else {
                        "configured"
                    }
                    .into(),
                    removed,
                }
            })
            .collect()
    }

    /// The scopes a client can offer: every provider's standing scopes, and
    /// every item a prefix points at, each with the prefix texts that name it.
    pub fn scope_table(&self) -> Vec<crate::protocol::ScopeInfo> {
        let mut out: Vec<crate::protocol::ScopeInfo> = Vec::new();
        let mut add = |provider: &str, item: Item| {
            if !out.iter().any(|s| s.id == item.id) {
                out.push(crate::protocol::ScopeInfo {
                    id: item.id,
                    label: item.label,
                    domain: item.domain,
                    kind: item.kind,
                    provider: provider.into(),
                    prefixes: Vec::new(),
                });
            }
        };
        for p in &self.registry.providers {
            for item in p.scopes() {
                add(p.name(), item);
            }
        }
        for b in &self.registry.prefixes {
            if let Some((p, item)) = self
                .registry
                .providers
                .iter()
                .find_map(|p| p.resolve(&b.scope).map(|i| (p, i)))
            {
                add(p.name(), item);
            }
        }
        for s in &mut out {
            s.prefixes = self
                .registry
                .prefixes
                .iter()
                .filter(|b| b.scope == s.id && !b.text.is_empty())
                .map(|b| b.text.clone())
                .collect();
        }
        out
    }

    /// The prefixes in force, as (name, text, provider), for `doctor`.
    pub fn prefixes(&self) -> Vec<(String, String, String)> {
        self.registry
            .prefixes
            .iter()
            .map(|b| (b.name.clone(), b.text.clone(), b.provider.clone()))
            .collect()
    }

    /// Find the item with this id. Every provider is asked; if two know it
    /// the answer is an error naming both, never "whichever came first".
    fn resolve(&self, id: &str) -> Result<Option<Item>, String> {
        self.resolve_with(id, |p| p.resolve(id))
    }

    /// [`Engine::resolve`] with the way each provider is asked chosen by the caller.
    fn resolve_with(
        &self,
        id: &str,
        ask: impl Fn(&dyn Provider) -> Option<Item>,
    ) -> Result<Option<Item>, String> {
        let mut found: Option<(&str, Item)> = None;
        for provider in &self.registry.providers {
            if let Some(item) = ask(provider.as_ref()) {
                if let Some((first, _)) = &found {
                    return Err(id_clash(id, first, provider.name()));
                }
                found = Some((provider.name(), item));
            }
        }
        Ok(found.map(|(_, item)| item))
    }

    /// Carry out `action` (default: the one marked default) on the item with `id`.
    /// An action that succeeded counts as a use of the item unless it says
    /// it is not one ([`Action::not_a_use`]).
    pub fn act(
        &self,
        id: &str,
        action: Option<&str>,
        context: &Context,
    ) -> Result<Outcome, String> {
        self.act_with(id, action, None, context)
    }

    /// [`act`](Self::act) on a pair: `with` is the id of the second item, for
    /// an action that names a relation (`Action::with`). The action must be
    /// given one, and it must be one the relation gives for this item (an
    /// action may not be pointed at an arbitrary item); a plain action takes
    /// none.
    pub fn act_with(
        &self,
        id: &str,
        action: Option<&str>,
        with: Option<&str>,
        context: &Context,
    ) -> Result<Outcome, String> {
        let mut item = self
            .resolve(id)?
            .ok_or_else(|| format!("no such item: {id}"))?;
        self.decorate_noted(&mut item)?;
        let action = match action {
            Some(wanted) => item
                .actions
                .iter()
                .find(|a| a.id == wanted)
                .ok_or_else(|| {
                    let offered: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
                    format!("item {id} has no action '{wanted}' (offered: {offered:?})")
                })?,
            None => item.actions.iter().find(|a| a.default).ok_or_else(|| {
                if item.actions.is_empty() {
                    format!("item {id} has no actions available")
                } else {
                    let offered: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
                    format!("item {id} has no default action; name one (offered: {offered:?})")
                }
            })?,
        };
        let second = self.second_item(&item, action, with)?;
        let integrator = self
            .registry
            .integrators
            .iter()
            .find(|i| i.can_run(&item, action))
            .ok_or_else(|| format!("nothing can carry out '{}' right now", action.id))?;
        let outcome = match &second {
            Some(second) => integrator.run_with(&item, action, second, context)?,
            None => integrator.run(&item, action, context)?,
        };
        // Use is the action's say, not the outcome's: entering a folder or
        // showing a command's output is a use; an invocation's own `show`,
        // `stop` and `rerun` are not (their ids are transient).
        if action.counts_as_use {
            self.registry.usage.record(&item.id);
        }
        Ok(outcome)
    }

    /// The second item of an action on a pair, checked: given exactly when the
    /// action names a relation, and one of what that relation gives for `item`.
    fn second_item(
        &self,
        item: &Item,
        action: &Action,
        with: Option<&str>,
    ) -> Result<Option<Item>, String> {
        let (relation, with) = match (&action.with, with) {
            (None, None) => return Ok(None),
            (None, Some(with)) => {
                return Err(format!(
                    "action '{}' takes no second item (it was given '{with}')",
                    action.id
                ));
            }
            (Some(relation), None) => {
                return Err(format!(
                    "action '{}' needs a second item from the relation '{relation}': name one with --with (manifold related {} {relation} lists the choices)",
                    action.id, item.id
                ));
            }
            (Some(relation), Some(with)) => (relation, with),
        };
        let given = std::sync::Mutex::new(Vec::new());
        let outcome = self.query_relation(
            "",
            None,
            Some(&item.id),
            Some(relation),
            Order::Stable,
            false,
            &Cancel::new(),
            &|s| {
                *given.lock().unwrap_or_else(|e| e.into_inner()) =
                    s.items.into_iter().map(|i| i.id).collect::<Vec<_>>()
            },
        );
        if let Some(error) = outcome.error {
            return Err(error);
        }
        let given = given.into_inner().unwrap_or_else(|e| e.into_inner());
        if !given.iter().any(|id| id == with) {
            return Err(format!(
                "'{with}' is not one of what '{relation}' gives for {} (manifold related {} {relation} lists them)",
                item.id, item.id
            ));
        }
        let mut second = self
            .resolve(with)?
            .ok_or_else(|| format!("no such item: {with}"))?;
        self.decorate_noted(&mut second)?;
        Ok(Some(second))
    }

    pub fn components(&self) -> Vec<Component> {
        let r = &self.registry;
        let part = |role: &str, name: &str| Component {
            role: role.into(),
            name: name.into(),
        };
        let mut out = Vec::new();
        out.extend(r.providers.iter().map(|p| part("provider", p.name())));
        out.extend(r.describers.iter().map(|d| part("describer", d.name())));
        out.extend(r.adapters.iter().map(|a| part("adapter", a.name())));
        out.extend(r.integrators.iter().map(|i| part("integrator", i.name())));
        out
    }

    /// The `ranking` line of `doctor`: which model orders results, how fast
    /// use fades, how much use is on record, and the domain weights set.
    fn ranking_check(&self) -> Check {
        let r = &self.registry;
        let weights = if r.weights.is_empty() {
            "no domain weights set".to_string()
        } else {
            let set: Vec<String> = r
                .weights
                .iter()
                .map(|(domain, points)| format!("{domain} {points:+}"))
                .collect();
            format!("domain weights (set by configuration): {}", set.join(", "))
        };
        Check::ok(
            "ranking",
            format!(
                "model {}: match class first, then score; use halves every {} days; \
                 {} item(s) with recorded use; {weights}",
                crate::rank::MODEL,
                (crate::usage::HALF_LIFE / 86_400.0) as u32,
                r.usage.entries()
            ),
        )
    }

    pub fn doctor(&self) -> Vec<Check> {
        let r = &self.registry;
        let mut checks = vec![r.usage.diagnose(), self.ranking_check()];
        if r.providers.is_empty() {
            checks.push(Check::missing(
                "domains",
                "no domains loaded",
                "nothing to search",
            ));
        } else {
            checks.push(Check::ok(
                "domains",
                format!("{} provider(s) loaded", r.providers.len()),
            ));
        }
        for o in &r.default_overrides {
            checks.push(Check::ok(
                "default action",
                format!(
                    "{}/{}: '{}' (set by configuration)",
                    o.domain, o.kind, o.action
                ),
            ));
        }
        for b in &r.prefixes {
            checks.push(if b.text.is_empty() {
                Check::ok(
                    "prefix",
                    format!("'{}' ({}) is removed by configuration", b.name, b.provider),
                )
            } else {
                Check::ok(
                    "prefix",
                    format!(
                        "{} narrows a query to '{}' ({})",
                        b.text, b.name, b.provider
                    ),
                )
            });
        }
        for problem in self
            .problems
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            checks.push(Check {
                name: "actions".into(),
                state: crate::protocol::CheckState::Degraded,
                detail: problem.clone(),
                cost: Some("that item is shown without actions".into()),
            });
        }
        for p in &r.providers {
            checks.extend(p.diagnose());
        }
        for d in &r.describers {
            checks.extend(d.diagnose());
        }
        for a in &r.adapters {
            checks.extend(a.diagnose());
        }
        for i in &r.integrators {
            checks.extend(i.diagnose());
        }
        checks
    }
}

/// Add what describers said to `item`, or say why not. A property, the icon or a
/// relation claimed twice is an error naming both claimants and nothing is
/// added. What the item had already counts as one claimant, called `first`.
fn apply_described(
    item: &mut Item,
    added: Vec<(&str, crate::plugin::Described)>,
    first: &str,
) -> Result<(), String> {
    let mut props: std::collections::HashMap<&str, &str> = Default::default();
    let mut icon: Option<&str> = item.icon.as_ref().map(|_| first);
    let mut rels: std::collections::HashMap<&str, &str> = item
        .relations
        .iter()
        .map(|r| (r.name.as_str(), first))
        .collect();
    let clash = |what: &str, name: &str, first: &str, second: &str| {
        Err(format!(
            "item {}: {what} '{name}' is claimed by both {first} and {second}; a {what} has one author",
            item.id
        ))
    };
    let label = |who: &str| {
        if who == first {
            who.to_string()
        } else {
            format!("describer '{who}'")
        }
    };
    for (who, said) in &added {
        for key in said.properties.keys() {
            if item.properties.contains_key(key) {
                return clash("property", key, first, &label(who));
            }
            if let Some(first) = props.insert(key, who) {
                return clash("property", key, &label(first), &label(who));
            }
        }
        if said.icon.is_some() {
            if let Some(first) = icon {
                return clash("icon", "icon", &label(first), &label(who));
            }
            icon = Some(who);
        }
        for r in &said.relations {
            if let Some(first) = rels.insert(&r.name, who) {
                return clash("relation", &r.name, &label(first), &label(who));
            }
        }
    }
    for (_, said) in added {
        item.properties.extend(said.properties);
        if said.icon.is_some() {
            item.icon = said.icon;
        }
        item.relations.extend(said.relations);
    }
    Ok(())
}

/// Drop the candidates a relation's filter does not pass. Providers may have
/// applied it already (see [`Query::filter`]); this makes ignoring it correct.
fn keep_passing(candidates: &mut Vec<Candidate>, filter: Option<&Filter>) {
    if let Some(filter) = filter {
        candidates.retain(|c| {
            filter.allows(&Sketch {
                name: &c.name,
                kind: &c.item.kind,
            })
        });
    }
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};

    fn median(mut v: Vec<Duration>) -> Duration {
        v.sort();
        v[v.len() / 2]
    }

    /// The sender is waiting for a batch that may never come: how long after
    /// the providers finish does it exit? (0.3.3 polled every 10 ms: about 5 ms
    /// on average, up to 10.)
    #[test]
    fn the_sender_exits_when_the_providers_finish_not_at_the_next_tick() {
        let mut took = Vec::new();
        for _ in 0..25 {
            let emit = |_: Snapshot| {};
            let list = Mutex::new(Merged::new(&emit));
            let (wake, finished, cancel) = (Condvar::new(), AtomicBool::new(false), Cancel::new());
            let exit = Mutex::new(None);
            let set_at = std::thread::scope(|scope| {
                scope.spawn(|| {
                    send_when_due(&list, &wake, &finished, &cancel);
                    *exit.lock().unwrap() = Some(Instant::now());
                });
                // Let it start waiting, at a moment that is not a multiple of anything.
                std::thread::sleep(Duration::from_millis(23));
                let at = Instant::now();
                drop(Finish {
                    list: &list,
                    wake: &wake,
                    finished: &finished,
                });
                at
            });
            took.push(exit.lock().unwrap().unwrap().duration_since(set_at));
        }
        let m = median(took.clone());
        assert!(m < Duration::from_millis(3), "median {m:?} of {took:?}");
    }

    /// A sender that starts after the providers are done does not wait at all.
    #[test]
    fn a_sender_that_starts_late_returns_at_once() {
        let emit = |_: Snapshot| {};
        let list = Mutex::new(Merged::new(&emit));
        let (wake, finished, cancel) = (Condvar::new(), AtomicBool::new(true), Cancel::new());
        let started = Instant::now();
        send_when_due(&list, &wake, &finished, &cancel);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    /// A changed list is sent when it is due (60 ms after the query started),
    /// not at the first 10 ms tick after that.
    #[test]
    fn the_first_snapshot_goes_out_when_it_is_due() {
        let mut slips = Vec::new();
        for _ in 0..15 {
            let sent = Mutex::new(None);
            let emit = |_: Snapshot| {
                sent.lock().unwrap().get_or_insert(Instant::now());
            };
            let list = Mutex::new(Merged::new(&emit));
            let (wake, finished, cancel) = (Condvar::new(), AtomicBool::new(false), Cancel::new());
            let started = list.lock().unwrap().started;
            std::thread::scope(|scope| {
                scope.spawn(|| send_when_due(&list, &wake, &finished, &cancel));
                // A batch arrives early; its snapshot is not due yet.
                std::thread::sleep(Duration::from_millis(7));
                {
                    let mut l = list.lock().unwrap();
                    let item = crate::model::Item::new("a", "d", "t", "a");
                    let candidate = Candidate::new(item);
                    let rank = Rank::new(0, Rating::NONE, 0, 0, 0);
                    l.merge(
                        vec![Ranked::new(candidate, rank)],
                        false,
                        Order::Stable,
                        |_| {},
                    );
                    wake.notify_all();
                }
                while sent.lock().unwrap().is_none() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                drop(Finish {
                    list: &list,
                    wake: &wake,
                    finished: &finished,
                });
            });
            let at = sent.lock().unwrap().unwrap();
            slips.push(at.duration_since(started).saturating_sub(FIRST_SNAPSHOT));
        }
        let m = median(slips.clone());
        assert!(
            m < Duration::from_millis(3),
            "median slip {m:?} of {slips:?}"
        );
        assert!(
            slips.iter().all(|s| *s < Duration::from_millis(60)),
            "{slips:?}"
        );
    }
}
