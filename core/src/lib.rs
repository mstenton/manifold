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
pub mod plugin;
pub mod protocol;
pub mod server;

pub use client::Client;
pub use model::{Action, Item};
pub use plugin::{Adapter, Cancel, Integrator, Provider, Query, Registry, Sink};
