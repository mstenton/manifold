//! The contracts that domains, plugins and Lua reach the core through.
//!
//! Three roles, all optional, all registered by the binary:
//! - a [`Provider`] contributes items,
//! - an [`Adapter`] offers actions for an item, from its type and properties
//!   only (never from who made it),
//! - an [`Integrator`] carries an action out against something outside
//!   Manifold, and says whether it can.

use crate::model::{Action, Item};
use crate::protocol::Check;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a client typed. Empty text means "show me your default list".
/// `domain`, when set, limits the question to one domain; the core only asks
/// providers that say they [`serve`](Provider::serves) it.
/// `scope`, when set, is the id of an item to look *inside* (a folder): the
/// core then asks only providers serving that item's domain, and `text`
/// filters what is inside it.
#[derive(Debug, Clone)]
pub struct Query {
    pub text: String,
    pub domain: Option<String>,
    pub scope: Option<String>,
}

/// What carrying out an action led to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// It was done; nothing more for the client to do.
    Done,
    /// Show what is inside the item with this id next (entering a folder).
    Browse(String),
}

/// Set when a newer query from the same client replaces this one. Providers
/// check it between units of work and stop early.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Where a provider sends results while it works. Each `emit` reaches the
/// client straight away, so a long search can stream.
pub struct Sink<'a> {
    emit: &'a mut dyn FnMut(Vec<(Item, u32)>),
    partial: bool,
}

impl<'a> Sink<'a> {
    pub(crate) fn new(emit: &'a mut dyn FnMut(Vec<(Item, u32)>)) -> Self {
        Sink {
            emit,
            partial: false,
        }
    }

    /// Send items that have no match score (everything ranks equally, then
    /// by how much each is used).
    pub fn emit(&mut self, items: Vec<Item>) {
        self.emit_scored(items.into_iter().map(|i| (i, 0)).collect());
    }

    /// Send items with a match score (higher is better, see
    /// [`Matcher`](crate::Matcher)). The core adds usage and orders each batch.
    pub fn emit_scored(&mut self, items: Vec<(Item, u32)>) {
        if !items.is_empty() {
            (self.emit)(items);
        }
    }

    /// Say that more results exist than were returned (the search was cut
    /// short or is unfinished).
    pub fn mark_partial(&mut self) {
        self.partial = true;
    }

    pub(crate) fn is_partial(&self) -> bool {
        self.partial
    }
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    /// Whether this provider has anything to say about `domain`. The core
    /// skips it for queries limited to another domain.
    fn serves(&self, _domain: &str) -> bool {
        true
    }
    fn query(&self, query: &Query, cancel: &Cancel, sink: &mut Sink);
    /// Find an item again by the id this provider gave it, so it can be acted on.
    fn resolve(&self, id: &str) -> Option<Item>;
    /// Ids this provider can name up front (a script's fixed items, say). The
    /// core checks them when the provider is registered: no id may be claimed
    /// twice, by this provider or by another. A provider whose ids are only
    /// known by looking (files, desktop entries) leaves this empty; those are
    /// caught if two providers ever resolve the same id (see
    /// [`id_clash`]).
    fn claimed_ids(&self) -> Vec<String> {
        Vec::new()
    }
    /// The id of the thing containing `id`, if this provider knows it. Lets a
    /// client offer "back" without knowing what a parent is.
    fn parent(&self, _id: &str) -> Option<String> {
        None
    }
    fn diagnose(&self) -> Vec<Check> {
        Vec::new()
    }
}

pub trait Adapter: Send + Sync {
    fn name(&self) -> &str;
    fn actions(&self, item: &Item) -> Vec<Action>;
    fn diagnose(&self) -> Vec<Check> {
        Vec::new()
    }
}

pub trait Integrator: Send + Sync {
    fn name(&self) -> &str;
    /// Whether this integrator can carry out `action` on `item` right now.
    /// An action nobody can carry out is not offered.
    fn can_run(&self, item: &Item, action: &Action) -> bool;
    fn run(&self, item: &Item, action: &Action) -> Result<Outcome, String>;
    fn diagnose(&self) -> Vec<Check> {
        Vec::new()
    }
}

/// What the daemon was built with. Registration order is the documented
/// order when two integrators could carry out the same action: it is set
/// explicitly by the binary, never by load timing.
#[derive(Default)]
pub struct Registry {
    pub(crate) providers: Vec<Arc<dyn Provider>>,
    pub(crate) adapters: Vec<Arc<dyn Adapter>>,
    pub(crate) integrators: Vec<Arc<dyn Integrator>>,
    pub(crate) usage: Arc<crate::usage::Usage>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a provider, unless an id it claims is already known to another
    /// provider (or is claimed twice). Nothing is added on error; the message
    /// names both providers.
    ///
    /// The rule is "no id may be known to two providers": a claim clashes
    /// with whatever an earlier provider can [`resolve`](Provider::resolve),
    /// and with an earlier provider's own claims resolving here.
    pub fn provider(mut self, p: Arc<dyn Provider>) -> Result<Self, String> {
        let mut seen = std::collections::HashSet::new();
        for id in p.claimed_ids() {
            if !seen.insert(id.clone()) {
                return Err(id_clash(&id, p.name(), p.name()));
            }
            if let Some(other) = self.providers.iter().find(|q| q.resolve(&id).is_some()) {
                return Err(id_clash(&id, other.name(), p.name()));
            }
        }
        for q in &self.providers {
            for id in q.claimed_ids() {
                if p.resolve(&id).is_some() {
                    return Err(id_clash(&id, q.name(), p.name()));
                }
            }
        }
        self.providers.push(p);
        Ok(self)
    }

    pub fn adapter(mut self, a: Arc<dyn Adapter>) -> Self {
        self.adapters.push(a);
        self
    }

    pub fn integrator(mut self, i: Arc<dyn Integrator>) -> Self {
        self.integrators.push(i);
        self
    }

    /// Where usage counts are kept. Without this they live in memory only.
    /// Pass an `Arc` to share one set of counts between registries, as a
    /// reload does, so a count recorded mid-reload is not lost.
    pub fn usage(mut self, usage: impl Into<Arc<crate::usage::Usage>>) -> Self {
        self.usage = usage.into();
        self
    }
}

/// The one message for "two providers know the same id", used when a
/// provider is registered and when an id turns out to be ambiguous later.
/// `first` and `second` are provider names (equal when one provider claims an
/// id twice).
pub fn id_clash(id: &str, first: &str, second: &str) -> String {
    if first == second {
        format!("id '{id}' is claimed twice by provider '{first}'")
    } else {
        format!("id '{id}' is claimed by both provider '{first}' and provider '{second}'")
    }
}
