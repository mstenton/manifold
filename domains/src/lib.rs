//! Manifold domains: what kinds of things mean.
//!
//! A domain defines its item types, the properties those items carry, and
//! the actions that apply to them. It holds no knowledge of where items come
//! from or how actions are carried out: no desktop entries, no `xdg-open`.
//! Plugins supply items and carry actions out; this crate is the shared
//! vocabulary between them (a provider and an integrator never need to know
//! about each other, only about the properties defined here).

pub mod apps;
pub mod commands;
pub mod files;
pub mod metrics;
