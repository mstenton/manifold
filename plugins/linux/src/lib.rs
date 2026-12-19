//! Manifold plugin for the Linux kernel's own interfaces (`/proc`, `/sys`),
//! not for any desktop: it would exist on a machine with no desktop. It
//! provides the `metrics` domain ([`manifold_domains::metrics`]): CPU use,
//! memory used and total, and CPU temperature where the kernel has a sensor.
//!
//! It reads plain files with `std`; a missing sensor means the item does not
//! exist, quietly. See [`Metrics`].

mod cpu;
mod metrics;
mod parse;
mod sensors;

pub use metrics::{Metrics, Paths};

use manifold_core::Registry;
use std::sync::Arc;

/// Register the provider, reading the machine's own `/proc` and `/sys`.
pub fn register(registry: Registry) -> Result<Registry, String> {
    registry.provider(Arc::new(Metrics::new(Paths::system())))
}
