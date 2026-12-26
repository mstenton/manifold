//! Manifold core: the generic concepts (items, actions, queries, clients).
//!
//! Nothing in this crate may name a domain, provider, adapter or integrator.
//! Those arrive through the traits in [`plugin`], registered by whoever
//! builds the daemon (the `manifold` binary), and the core must start and
//! answer queries with none of them loaded.
//!
//! # Stability
//! The wire protocol ([`protocol`]) is **unstable** until 1.0
//! ([`protocol::PROTOCOL`] says so on every connection).

pub mod client;
pub mod engine;
pub mod model;
pub mod persist;
pub mod plugin;
pub mod protocol;
pub mod rank;
pub mod server;
pub mod signal;
pub mod usage;
pub mod watch;

pub use client::{Client, Watch};
pub use model::{Action, Context, Item, Param, Relation};
pub use plugin::{
    Adapter, Answer, Bell, Cached, Cancel, DefaultOverride, Described, Describer, Filter,
    Integrator, Live, Outcome, Prefix, Provider, Query, Registry, RelationSpec, Sink, Sketch,
    Watching, id_clash,
};
pub use rank::{Candidate, Class, Order, Rank, Ranked, Rating, Scorer};
pub use usage::Usage;
