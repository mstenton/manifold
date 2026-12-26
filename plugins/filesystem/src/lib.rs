//! Manifold plugin for the filesystem.
//!
//! Provides `file` and `folder` items ([`Filesystem`]): the top level of the
//! home folder, the inside of any folder, and search over a shared in-memory
//! walk (see [`walk`]). Also carries out `enter` ([`Navigate`]). The walk is
//! not specific to Linux; opening files is another plugin's job.

mod detail;
mod facts;
mod listing;
mod navigate;
mod provider;
mod rules;
pub mod walk;

pub use detail::FileDetail;
pub use facts::FileFacts;
pub use navigate::Navigate;
pub use provider::{Filesystem, Settings};
pub use rules::DEFAULT_IGNORES;
pub use walk::Limits;

use manifold_core::Registry;
use std::sync::Arc;

/// Add this plugin's provider and integrator to `registry`.
///
/// Fails only if the provider's ids clash with another provider's already in
/// `registry` (see [`Registry::provider`]).
pub fn register(registry: Registry, settings: Settings) -> Result<Registry, String> {
    Ok(registry
        .provider(Arc::new(Filesystem::new(settings)))?
        .describer(Arc::new(FileFacts))?
        .describer(Arc::new(FileDetail::new()))?
        .integrator(Arc::new(Navigate)))
}
