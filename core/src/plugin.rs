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
    pub(crate) usage: crate::usage::Usage,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn provider(mut self, p: Arc<dyn Provider>) -> Self {
        self.providers.push(p);
        self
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
    pub fn usage(mut self, usage: crate::usage::Usage) -> Self {
        self.usage = usage;
        self
    }
}
