//! The contracts that domains, plugins and configuration reach the core through.
//!
//! Three roles, all optional, all registered by the binary:
//! - a [`Provider`] contributes items,
//! - an [`Adapter`] offers actions for an item, from its type and properties
//!   only (never from who made it),
//! - an [`Integrator`] carries an action out against something outside
//!   Manifold, and says whether it can.

use crate::model::{Action, Context, Item};
use crate::protocol::Check;
use crate::rank::Candidate;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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
    /// Follow this relation from `scope` (see [`RelationSpec`]). Only a
    /// provider that declared it answers (`Answer::Provider`) is asked such a
    /// query; `scope` is then the item the relation starts from.
    pub relation: Option<String>,
    /// With `relation`: the item it starts from, as a client sees it
    /// (described: it carries what describers added, such as a file's
    /// `mime`). A provider that answers a relation reads it here and never
    /// has to find the item itself, which it may know nothing of.
    pub origin: Option<std::sync::Arc<Item>>,
    /// Only what passes is wanted (a relation answered by a [`Filter`]: the
    /// files an app opens). A provider that can test cheaply, before it
    /// ranks or builds anything, uses it to skip most of what it holds; the
    /// core applies it to whatever comes back anyway, so ignoring it is
    /// correct and only slower.
    pub filter: Option<Filter>,
}

/// What a [`Filter`] sees of a candidate before it is an item: enough to
/// decide cheaply, with no stat and no read.
#[derive(Debug, Clone, Copy)]
pub struct Sketch<'a> {
    /// What a person would call it (a file's name).
    pub name: &'a str,
    /// The item's `kind` (`file`, `folder`).
    pub kind: &'a str,
}

/// A predicate over [`Sketch`]es, made by a describer for a relation of the
/// [`Answer::Filter`] kind. Cheap to call, since a provider may call it for
/// every entry it holds, and cheap to clone.
#[derive(Clone)]
pub struct Filter(Arc<dyn Fn(&Sketch) -> bool + Send + Sync>);

impl Filter {
    pub fn new(test: impl Fn(&Sketch) -> bool + Send + Sync + 'static) -> Self {
        Filter(Arc::new(test))
    }

    pub fn allows(&self, sketch: &Sketch) -> bool {
        (self.0)(sketch)
    }
}

impl std::fmt::Debug for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Filter(..)")
    }
}

/// A relation a provider gives or answers, or a describer declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationSpec {
    /// The name clients use (`folder`, `open-with`).
    pub name: String,
    /// What people read for it (`Folder`, `Open with`).
    pub label: String,
    pub answer: Answer,
}

impl RelationSpec {
    pub fn new(name: impl Into<String>, label: impl Into<String>, answer: Answer) -> Self {
        RelationSpec {
            name: name.into(),
            label: label.into(),
            answer,
        }
    }
}

/// Who answers a relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The item holds the answer: its [`Relation::target`](crate::model::Relation).
    Stored,
    /// A provider that declared the name answers a scoped query
    /// (`Query::relation`). One provider per name: two is an error.
    Provider,
    /// A describer answers with a [`Filter`] over the items of `domain`: the
    /// relation leads to everything in that domain that passes (the files an
    /// app opens). The providers of the domain are asked, with the filter.
    Filter { domain: String },
}

impl Answer {
    /// The word `manifold related` prints.
    pub fn kind(&self) -> &'static str {
        match self {
            Answer::Stored => "stored",
            Answer::Provider | Answer::Filter { .. } => "queried",
        }
    }
}

/// A short text at the start of a query that narrows where it goes: a
/// provider says "I answer to `>`", and the core turns `> df -h` into the
/// query `df -h` scoped to the item `scope`. The core knows no prefix; it
/// only keeps the table. See [`Registry::provider`] and
/// [`Registry::rebind_prefixes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefix {
    /// Stable name, what configuration refers to to rebind or remove it.
    pub name: String,
    /// The default text (no whitespace, not empty).
    pub text: String,
    /// The id of the item the query is scoped to.
    pub scope: String,
}

impl Prefix {
    pub fn new(name: impl Into<String>, text: impl Into<String>, scope: impl Into<String>) -> Self {
        Prefix {
            name: name.into(),
            text: text.into(),
            scope: scope.into(),
        }
    }
}

/// A prefix as bound in a registry: who registered it, and the text in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bound {
    pub provider: String,
    pub name: String,
    pub text: String,
    /// What the provider registered it as (before any rebinding).
    pub default_text: String,
    pub scope: String,
}

/// An explicit choice of default action for one kind of item, made by
/// configuration (not by an adapter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultOverride {
    pub domain: String,
    pub kind: String,
    pub action: String,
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
    emit: &'a mut dyn FnMut(Vec<Candidate>),
    partial: bool,
    failure: Option<String>,
}

impl<'a> Sink<'a> {
    pub(crate) fn new(emit: &'a mut dyn FnMut(Vec<Candidate>)) -> Self {
        Sink {
            emit,
            partial: false,
            failure: None,
        }
    }

    /// Say that the question could not be answered (a folder that cannot be
    /// read), as opposed to answered with nothing. The query ends with an error
    /// carrying `message`; results already sent stay. The first failure wins.
    pub fn fail(&mut self, message: impl Into<String>) {
        self.failure.get_or_insert_with(|| message.into());
    }

    pub(crate) fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    /// Offer items matched by their label alone. A provider with a lot to
    /// search offers only what could match (see [`Scorer`](crate::Scorer)); the core rates
    /// and orders what it is given.
    pub fn emit(&mut self, items: Vec<Item>) {
        self.offer(items.into_iter().map(Candidate::new).collect());
    }

    /// Offer candidates: each says what to match it by, never how well it
    /// matches. The core rates every one with the same rules and orders them
    /// (see [`rank`](crate::rank)). A candidate that does not match the query
    /// is dropped: the core, not the provider, decides what matches.
    pub fn offer(&mut self, candidates: Vec<Candidate>) {
        if !candidates.is_empty() {
            (self.emit)(candidates);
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

/// How a provider's answer can change by itself, for something being watched
/// (see [`Provider::live`]). The core reads the declaration and obeys it; it
/// never asks *how* a provider knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    /// The answer does not change by itself: it is asked once (and again after
    /// a reload).
    Static,
    /// The answer changes with time. The core asks again as often as a watcher
    /// wants, but never more often than `every`, and calls
    /// [`Provider::sample`] once per period for all the watchers together.
    Sampled { every: Duration },
    /// The provider says when something may have changed, by ringing the
    /// [`Bell`] it was given in [`Provider::attach`].
    Pushed,
}

/// What is being watched, as a provider sees it.
#[derive(Debug, Clone, Copy)]
pub enum Watching<'a> {
    /// One item, by id.
    Item(&'a str),
    /// A query (a list).
    Query(&'a Query),
}

/// How a provider tells the core that something it answers may have changed.
/// Cheap, any thread, any number of times: rings that arrive close together
/// make one new answer. Spurious rings are harmless.
#[derive(Clone)]
pub struct Bell(Arc<dyn Fn() + Send + Sync>);

impl Bell {
    pub fn new(ring: impl Fn() + Send + Sync + 'static) -> Self {
        Bell(Arc::new(ring))
    }

    /// A bell nobody hears (nothing is watching, or no hub).
    pub fn silent() -> Self {
        Bell::new(|| {})
    }

    pub fn ring(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for Bell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bell")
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
    /// [`Provider::resolve`] for a look at one item (the `item` request),
    /// which runs off the connection's thread and may take longer: a provider
    /// that reads more than it lists (content, a slow mount) overrides this
    /// and returns early once `cancel` is set (the client went away). The
    /// default is `resolve`, which is quick.
    fn lookup(&self, id: &str, _cancel: &Cancel) -> Option<Item> {
        self.resolve(id)
    }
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
    /// Prefixes this provider answers to. The core rejects two bindings of
    /// the same text (or the same name) with an error naming both providers.
    fn prefixes(&self) -> Vec<Prefix> {
        Vec::new()
    }
    /// Describe the item with this id as a candidate, exactly as this provider
    /// would offer it for a search that matched it, or `None` if a search of
    /// this provider would not offer it now (it is gone, outside what the
    /// provider searches, or ignored by its rules). The core uses it to bring a
    /// frequently used item into a ranked query's list when the provider's own
    /// shortlist cut it: the provider never learns that use exists, and the core
    /// rates the candidate like any other. The default is `None`: a provider
    /// that returns everything it has (apps) needs no rescue, and one whose
    /// plain search offers nothing (the commands prompt) must not have its
    /// items appear in it.
    fn rescue(&self, _id: &str) -> Option<Candidate> {
        None
    }
    /// Places this provider offers as standing scopes (a query's `scope` can
    /// name them): the commands prompt, a file root. Not every scope: any
    /// folder can be one, and they are not listed. Empty by default.
    fn scopes(&self) -> Vec<Item> {
        Vec::new()
    }
    fn diagnose(&self) -> Vec<Check> {
        Vec::new()
    }
    /// Relations this provider gives its items (`Answer::Stored`: it puts a
    /// [`Relation`](crate::model::Relation) with a target on them) or answers
    /// (`Answer::Provider`: it gets `Query { relation, scope }`). The core
    /// rejects two providers answering one name. Empty by default.
    fn relations(&self) -> Vec<RelationSpec> {
        Vec::new()
    }
    /// Whether the answer to what is being watched changes by itself, and how
    /// the core finds out. Asked of every provider for every watched id and
    /// query, so it must be cheap (no I/O worth the name) and must say
    /// [`Live::Static`] for what is not this provider's. The default is
    /// `Static`: a provider that never says otherwise is asked once.
    fn live(&self, _what: Watching<'_>) -> Live {
        Live::Static
    }
    /// Take one fresh reading. Called by the core for a [`Live::Sampled`]
    /// provider, once per period for *all* its watchers together (never once per
    /// watch), and only while someone is watching; `query` and `resolve` then
    /// answer from the latest reading. A provider that re-reads the world on
    /// each question leaves this empty.
    fn sample(&self) {}
    /// Called whenever the core installs a new engine (at start and on each
    /// reload) with the bell to ring. A [`Live::Pushed`] provider keeps it.
    fn attach(&self, _bell: Bell) {}
}

/// What a describer adds to an item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Described {
    /// Properties to add. A name the provider (or another describer) already
    /// set is a clash, not an overwrite.
    pub properties: serde_json::Map<String, serde_json::Value>,
    /// An icon name, for an item that has none.
    pub icon: Option<String>,
    /// Relations to add: stored (with a target) or queried (a name that a
    /// provider answers; see [`RelationSpec`]).
    pub relations: Vec<crate::model::Relation>,
}

impl Described {
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty() && self.icon.is_none() && self.relations.is_empty()
    }

    pub fn property(
        mut self,
        name: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.properties.insert(name.into(), value.into());
        self
    }
}

/// Adds properties and relations to an item from what it is (its domain,
/// type and properties), never from which provider made it, as an adapter
/// does for actions. Describers run before adapters, on every item that goes
/// to a client, and each sees only the item as the provider made it: not what
/// another describer added. Two describers claiming one property, the icon or
/// a relation name, or one claiming what the provider set, is an error for that
/// item (it is left as the provider made it, with no actions) and `doctor`
/// says so.
/// What a describer knows of an item's detail without reading anything.
#[derive(Debug, Clone)]
pub enum Cached {
    /// This describer has no detail for the item.
    NotApplicable,
    /// It has some, and has not read it yet (or what it read is out of date).
    Missing,
    Ready(Described),
}

pub trait Describer: Send + Sync {
    fn name(&self) -> &str;
    /// The listed tier: cheap, no content reads (a stat is fine, a file read
    /// is not). Runs on the rows a query keeps, after ranking, and wherever
    /// else an item leaves the core (`item`, `related`, a watch, `act`).
    fn listed(&self, _item: &Item) -> Described {
        Described::default()
    }
    /// The detail tier: what costs a read to find out (a file's content type,
    /// an image's size). Never run for a list of rows: only for `item` asked
    /// with detail and for one watched item. It may be slow, so it checks
    /// `cancel`, and it keeps what it found (see [`cached_detail`](Self::cached_detail)).
    fn detail(&self, _item: &Item, _cancel: &Cancel) -> Described {
        Described::default()
    }
    /// What [`detail`](Self::detail) would say, if it already knows: never reads
    /// content. [`Cached::NotApplicable`] when this describer has no detail for
    /// the item at all.
    fn cached_detail(&self, _item: &Item) -> Cached {
        Cached::NotApplicable
    }
    /// Relations this describer answers itself, each a [`Answer::Filter`]. One
    /// answerer per name, as for providers.
    fn relations(&self) -> Vec<RelationSpec> {
        Vec::new()
    }
    /// The filter for `relation` (one of [`relations`](Self::relations)) from
    /// `item`, the item as a client sees it. `None`: nothing to follow from
    /// this item.
    fn filter(&self, _item: &Item, _relation: &str) -> Option<Filter> {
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
    /// `context` is what the client knew when it acted (see [`Context`]); an
    /// integrator uses what it needs and falls back to the daemon's own
    /// environment for what is absent.
    fn run(&self, item: &Item, action: &Action, context: &Context) -> Result<Outcome, String>;
    /// Carry out an action that is on a pair (`action.with` names the
    /// relation `with` came from; the core has checked it is one of the
    /// relation's answers). Only an integrator that can run such an action
    /// implements it.
    fn run_with(
        &self,
        _item: &Item,
        action: &Action,
        _with: &Item,
        _context: &Context,
    ) -> Result<Outcome, String> {
        Err(format!("'{}' cannot be carried out on a pair", action.id))
    }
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
    pub(crate) describers: Vec<Arc<dyn Describer>>,
    pub(crate) adapters: Vec<Arc<dyn Adapter>>,
    pub(crate) integrators: Vec<Arc<dyn Integrator>>,
    pub(crate) usage: Arc<crate::usage::Usage>,
    pub(crate) prefixes: Vec<Bound>,
    /// Which action is the default for items of a (domain, type), as set by
    /// configuration. See [`Registry::default_override`].
    pub(crate) default_overrides: Vec<DefaultOverride>,
    /// Rebindings from configuration, by prefix name; `None` removes it.
    overrides: std::collections::BTreeMap<String, Option<String>>,
    /// Points added to the score of every result of a domain (see
    /// [`Registry::weights`]).
    pub(crate) weights: std::collections::BTreeMap<String, i32>,
    /// Every relation declared, with who declared it.
    pub(crate) relations: Vec<(String, RelationSpec)>,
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
        for prefix in p.prefixes() {
            let text = match self.overrides.get(&prefix.name) {
                Some(Some(text)) => Some(text.clone()),
                Some(None) => None,
                None => Some(prefix.text.clone()),
            };
            let bound = Bound {
                provider: p.name().into(),
                name: prefix.name,
                text: text.clone().unwrap_or_default(),
                default_text: prefix.text.clone(),
                scope: prefix.scope,
            };
            if let Some(text) = &text {
                check_prefix_text(text)?;
            }
            if let Some(other) = self.prefixes.iter().find(|b| b.name == bound.name) {
                return Err(format!(
                    "prefix name '{}' is registered by both provider '{}' and provider '{}'",
                    bound.name, other.provider, bound.provider
                ));
            }
            if text.is_some() {
                if let Some(other) = self.prefixes.iter().find(|b| b.text == bound.text) {
                    return Err(prefix_clash(&bound.text, other, &bound));
                }
                self.prefixes.push(bound);
            } else {
                // Removed by configuration: remembered by name only.
                self.prefixes.push(Bound {
                    text: String::new(),
                    ..bound
                });
            }
        }
        for spec in p.relations() {
            self.declare_relation(p.name(), spec)?;
        }
        self.providers.push(p);
        Ok(self)
    }

    /// Record a relation name. One name has one label and, unless it is only
    /// ever stored, one answerer: a second declaration of a queried name is an
    /// error naming both declarers, never "whichever came first".
    pub(crate) fn declare_relation(
        &mut self,
        owner: &str,
        spec: RelationSpec,
    ) -> Result<(), String> {
        let known = self
            .relations
            .iter()
            .find(|(_, r)| r.name == spec.name)
            .map(|(first, r)| (first.clone(), r.clone()));
        if let Some((first, other)) = known {
            if other.answer == Answer::Stored
                && spec.answer == Answer::Stored
                && other.label == spec.label
            {
                // Several providers may each store the same relation on their own items.
                self.relations.push((owner.into(), spec));
                return Ok(());
            }
            return Err(format!(
                "relation '{}' is declared by both '{first}' and '{owner}'; a relation name has one answerer (and one label)",
                spec.name
            ));
        }
        self.relations.push((owner.into(), spec));
        Ok(())
    }

    /// Make `action` the default for every item of `domain` and `kind` that
    /// offers it, whatever the adapters declared (a plain override of a
    /// default, and the way to settle two adapters that both declared one).
    /// An item that does not offer the action keeps what it had. Setting the
    /// same (domain, kind) twice is an error naming both actions.
    pub fn default_override(
        mut self,
        domain: &str,
        kind: &str,
        action: &str,
    ) -> Result<Self, String> {
        if let Some(other) = self
            .default_overrides
            .iter()
            .find(|o| o.domain == domain && o.kind == kind)
        {
            return Err(format!(
                "the default action for {domain}/{kind} is set twice: '{}' and '{action}'",
                other.action
            ));
        }
        self.default_overrides.push(DefaultOverride {
            domain: domain.into(),
            kind: kind.into(),
            action: action.into(),
        });
        Ok(self)
    }

    /// Apply prefix changes from configuration: `name -> Some(text)` rebinds a
    /// prefix, `name -> None` removes it. Fails if a name is unknown, a text is
    /// not valid, or two prefixes end up with the same text (the message names
    /// both providers). Call it once, after the providers are registered.
    pub fn rebind_prefixes(
        mut self,
        changes: impl IntoIterator<Item = (String, Option<String>)>,
    ) -> Result<Self, String> {
        let changes: Vec<_> = changes.into_iter().collect();
        for (name, text) in &changes {
            let Some(bound) = self.prefixes.iter_mut().find(|b| b.name == *name) else {
                let known: Vec<&str> = self.prefixes.iter().map(|b| b.name.as_str()).collect();
                return Err(format!(
                    "no prefix named '{name}' (known: {})",
                    if known.is_empty() {
                        "none".into()
                    } else {
                        known.join(", ")
                    }
                ));
            };
            match text {
                Some(text) => {
                    check_prefix_text(text)?;
                    bound.text = text.clone();
                }
                None => bound.text = String::new(),
            }
            self.overrides.insert(name.clone(), text.clone());
        }
        let live: Vec<&Bound> = self
            .prefixes
            .iter()
            .filter(|b| !b.text.is_empty())
            .collect();
        for (n, b) in live.iter().enumerate() {
            if let Some(other) = live[..n].iter().find(|o| o.text == b.text) {
                return Err(prefix_clash(&b.text, other, b));
            }
        }
        Ok(self)
    }

    /// Add a describer. Registration order is the order its additions are
    /// listed in; nothing else depends on it.
    pub fn describer(mut self, d: Arc<dyn Describer>) -> Result<Self, String> {
        for spec in d.relations() {
            self.declare_relation(d.name(), spec)?;
        }
        self.describers.push(d);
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
    /// Add `points` to the score of every result in a domain (whole points,
    /// -100 to 100; 0 by default for every domain). A weight lifts a domain
    /// only among results of the same match class, never across classes. A
    /// domain no provider serves is an error naming it.
    pub fn weights(
        mut self,
        weights: std::collections::BTreeMap<String, i32>,
    ) -> Result<Self, String> {
        for (domain, points) in &weights {
            if !self.providers.iter().any(|p| p.serves(domain)) {
                return Err(format!(
                    "no domain named '{domain}' to weight (a domain some provider serves, \
                     such as apps, files or commands, or one your own items declare)"
                ));
            }
            if !(-100..=100).contains(points) {
                return Err(format!(
                    "the weight for '{domain}' is {points}; weights are whole points from -100 to 100"
                ));
            }
        }
        self.weights = weights;
        Ok(self)
    }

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

fn check_prefix_text(text: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return Err(format!(
            "prefix '{text}' is not valid: it must be non-empty and contain no whitespace"
        ));
    }
    Ok(())
}

fn prefix_clash(text: &str, first: &Bound, second: &Bound) -> String {
    format!(
        "prefix '{text}' is claimed by both provider '{}' (prefix '{}') and provider '{}' (prefix '{}')",
        first.provider, first.name, second.provider, second.name
    )
}
