//! Manifold plugin for POSIX shells: it runs command lines and keeps track of
//! the runs.
//!
//! One package for one ecosystem (the shell and the processes it starts), kept
//! apart from the desktop plugin because it would exist on a machine with no
//! desktop. It holds the provider of the prompt, typed commands and
//! invocations ([`Commands`]) and the integrator that starts them ([`Shell`]).
//! It depends on the core and on the domain definitions, never on another
//! plugin; the binary decides to register it and hands it a terminal.

mod integrator;
mod provider;
mod spawn;
mod store;

pub use integrator::{Shell, TerminalWrap};
pub use provider::Commands;
pub use store::Store;

use manifold_core::Registry;
use std::sync::Arc;

/// What the binary configures for this plugin.
#[derive(Default)]
pub struct Settings {
    /// Runs a command line inside a terminal; `None` if there is none (the
    /// `terminal` action is then not offered).
    pub terminal: Option<TerminalWrap>,
    /// The shell and its "run this line" flag. Default: `sh -c`.
    pub shell: Option<Vec<String>>,
}

/// Add this plugin's provider (which also registers the `>` prefix) and
/// integrator to `registry`.
pub fn register(registry: Registry, settings: Settings) -> Result<Registry, String> {
    let store = Arc::new(Store::new());
    let shell = settings
        .shell
        .unwrap_or_else(|| vec!["sh".to_string(), "-c".to_string()]);
    Ok(registry
        .provider(Arc::new(Commands::new(Arc::clone(&store))))?
        .integrator(Arc::new(Shell::new(store, shell, settings.terminal))))
}
