//! Manifold plugin for freedesktop systems.
//!
//! One package for one ecosystem: it knows how desktop entries are found and
//! read ([`DesktopEntries`], a provider of `app` items) and how to start a
//! process ([`Process`], an integrator that carries out app actions) and how
//! to open files and folders ([`Open`], an integrator). It
//! depends on the core and on the domain definitions, never on another
//! plugin; the binary decides to register it.

mod desktop_entry;
mod env;
mod exec;
mod filetypes;
mod index;
mod mime;
mod open;
mod process;
mod provider;
mod terminal;

pub use env::Env;
pub use filetypes::FileTypes;
pub use mime::{MimeDb, Mimes};
pub use open::Open;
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
    /// The command that opens files and folders, ahead of `xdg-open`
    /// (for example `gio open`). The path is appended.
    pub opener: Option<String>,
}

/// Wraps a command line in the chosen terminal emulator. The binary hands one
/// to plugins that want to run things in a terminal, so none of them
/// duplicates the choice of terminal or depends on this plugin.
pub type TerminalWrap = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

/// The terminal this plugin would use (same choice as for apps that need one),
/// as a function, or `None` if there is no terminal.
pub fn terminal_wrapper(env: &Env, configured: Option<&str>) -> Option<TerminalWrap> {
    let terminal = terminal::choose(configured, env).terminal?;
    Some(Arc::new(move |command: &[String]| terminal.wrap(command)))
}

/// Add this plugin's provider and integrator to `registry`.
///
/// Fails only if the provider's ids clash with another provider's already in
/// `registry` (see [`Registry::provider`]).
pub fn register(registry: Registry, env: Env, settings: &Settings) -> Result<Registry, String> {
    let mimes = Arc::new(Mimes::new(MimeDb::load(&env.data_dirs())));
    Ok(registry
        .provider(Arc::new(DesktopEntries::new(env.clone())))?
        .describer(Arc::new(FileTypes::new(mimes)))
        .integrator(Arc::new(Process::new(
            env.clone(),
            settings.terminal.as_deref(),
        )))
        .integrator(Arc::new(Open::new(env, settings.opener.as_deref()))))
}
