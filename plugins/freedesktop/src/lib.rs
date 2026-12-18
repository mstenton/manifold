//! Manifold plugin for freedesktop systems.
//!
//! One package for one ecosystem: it knows how desktop entries are found and
//! read ([`DesktopEntries`], a provider of `app` items) and how to start a
//! process ([`Process`], an integrator that carries out app actions). It
//! depends on the core and on the domain definitions, never on another
//! plugin; the binary decides to register it.

mod desktop_entry;
mod env;
mod exec;
mod index;
mod process;
mod provider;
mod terminal;

pub use env::Env;
pub use process::Process;
pub use provider::DesktopEntries;
pub use terminal::FALLBACKS as TERMINAL_FALLBACKS;

use manifold_core::Registry;
use std::sync::Arc;

/// What a user can configure for this plugin.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// The terminal emulator to use for apps that need one, ahead of
    /// `$TERMINAL` and the built-in list.
    pub terminal: Option<String>,
}

/// Add this plugin's provider and integrator to `registry`.
pub fn register(registry: Registry, env: Env, settings: &Settings) -> Registry {
    registry
        .provider(Arc::new(DesktopEntries::new(env.clone())))
        .integrator(Arc::new(Process::new(env, settings.terminal.as_deref())))
}
