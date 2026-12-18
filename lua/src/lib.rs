//! Manifold's Lua configuration.
//!
//! `init.lua` runs once, when the daemon starts or on `manifold reload`, and
//! produces *data*: settings, items and action rules. No Lua runs while a
//! query is being answered (see `docs/slices/01-apps-and-files.org` for why
//! that is a known limit, not a rule). The script cannot start processes or
//! touch files: its standard library is cut down (see `script.rs`), and the
//! only commands that ever run are the ones an action rule describes, started
//! by the same process integrator that launches apps.
//!
//! The script sees one global table, `manifold`:
//!
//! ```lua
//! manifold.settings{ terminal = "kitty", opener = "gio open", prefixes = { commands = "!" },
//!                    file_roots = { "~", "/mnt/data" }, ignore = { "*.o" },
//!                    weights = { apps = 40 } }  -- whole points added to a domain's results
//!
//! manifold.item{ id = "proj:manifold", label = "Manifold", domain = "files",
//!                type = "folder", properties = { path = "~/Projects/manifold" } }
//!
//! manifold.action{ id = "edit", label = "Edit",
//!                  applies_to = { domain = "files", type = "file" },
//!                  run = { "{terminal}", "nvim", "{path}" } }
//! ```
//!
//! This crate knows items, rules and settings as data. Which plugin a setting
//! reaches is the binary's decision, so this crate depends on core and
//! domains only.

mod provider;
mod rules;
mod script;

pub use provider::{LuaProvider, Source};
pub use rules::{LuaActions, Rule};
pub use script::{load, load_str};

/// Apply the script's `manifold.default` choices to `registry`. Fails if
/// two choices name the same (domain, type).
pub fn register_defaults(registry: Registry, config: &Config) -> Result<Registry, String> {
    config.defaults.iter().try_fold(registry, |registry, d| {
        registry.default_override(&d.domain, &d.kind, &d.action)
    })
}

use manifold_core::{Item, Registry};
use std::sync::Arc;

/// What `manifold.settings{...}` can set. Each field is `None` or empty when
/// the script did not mention it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// Terminal emulator for apps that need one.
    pub terminal: Option<String>,
    /// Command that opens files and folders (the path is appended).
    pub opener: Option<String>,
    /// Folders to search, `~` already expanded. `None`: the default (home).
    pub file_roots: Option<Vec<String>>,
    /// Extra ignore patterns for file search (gitignore syntax).
    pub ignore: Vec<String>,
    /// Prefix changes by prefix name: `Some(text)` rebinds, `None` removes.
    pub prefixes: std::collections::BTreeMap<String, Option<String>>,
    /// The shell commands run under, and the flag that makes it run a line
    /// (`["sh", "-c"]`). `None`: the default.
    pub shell: Option<Vec<String>>,
    /// Whole points added to the score of every result in a domain.
    pub weights: std::collections::BTreeMap<String, i32>,
}

/// A default action chosen by `manifold.default{...}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultChoice {
    pub domain: String,
    pub kind: String,
    pub action: String,
}

/// Everything `init.lua` produced.
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub settings: Settings,
    pub items: Vec<Item>,
    pub rules: Vec<Rule>,
    /// Explicit choices of default action, in the order the script made them.
    pub defaults: Vec<DefaultChoice>,
    /// Where it came from, for `doctor`.
    pub source: Source,
}

/// Add the items the script declared. Fails if an item's id is already
/// known to another provider, or is used twice: the core's rule, see
/// [`Registry::provider`].
pub fn register_items(registry: Registry, config: &Config) -> Result<Registry, String> {
    registry.provider(Arc::new(LuaProvider::new(
        config.items.clone(),
        config.rules.len(),
        config.source.clone(),
    )))
}

/// Add the script's action rules. The order relative to other adapters only
/// affects how actions are listed: a rule never silently takes over a
/// built-in action (the same id is an error unless the rule says
/// `replaces`) and is the default only if it says `default = true`.
pub fn register_actions(registry: Registry, config: &Config) -> Registry {
    registry.adapter(Arc::new(LuaActions::new(
        config.rules.clone(),
        config.settings.terminal.clone(),
    )))
}
