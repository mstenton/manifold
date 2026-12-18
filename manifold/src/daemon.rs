//! `manifold daemon`: the service. This is the one place that decides what
//! is registered with the core.

use crate::{identity, paths};
use manifold_core::server::Reload;
use manifold_core::{Registry, Usage, server};
use manifold_domains::apps::AppsAdapter;
use manifold_domains::commands::CommandsAdapter;
use manifold_domains::files::FilesAdapter;
use manifold_lua as lua;
use manifold_plugin_filesystem as filesystem;
use manifold_plugin_freedesktop as freedesktop;
use manifold_plugin_shell as shell;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run() -> Result<(), String> {
    let dir = paths::runtime_dir()?;
    server::prepare_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    // One daemon at a time. A daemon being replaced may still hold the lock
    // for a moment, so wait briefly before giving up.
    let lock = match lock(&paths::lock_path()?)? {
        Some(lock) => lock,
        None => return Ok(()), // another daemon is running; nothing to do
    };

    let usage = Arc::new(paths::usage_file().map_or_else(Usage::in_memory, Usage::persistent));
    // A broken config must not stop the daemon: start on the defaults and
    // let `doctor` say what is wrong until a reload succeeds.
    let (registry, problem) = match build(&usage) {
        Ok(registry) => (registry, None),
        Err(problem) => (assemble(&usage, &lua::Config::default())?, Some(problem)),
    };
    let reload = Reload {
        rebuild: Some(Box::new(move || build(&usage))),
        problem,
    };
    let listener = server::bind(&dir).map_err(|e| format!("cannot bind socket: {e}"))?;
    let result = server::serve_with(registry, reload, identity::server_info(), listener);
    drop(lock);
    result.map_err(|e| format!("server stopped: {e}"))
}

/// Read the configuration and build what the daemon is made of from it. Used
/// at start-up and by every `reload`; an `Err` means "keep what is running".
fn build(usage: &Arc<Usage>) -> Result<Registry, String> {
    let config = match paths::config_file() {
        Some(path) => lua::load(&path, paths::home().as_deref())?,
        None => lua::Config::default(),
    };
    assemble(usage, &config)
}

/// What this daemon is made of. The one place that names plugins: the core
/// knows none of them, and plugins know nothing of each other. Settings from
/// the configuration are handed to the plugin each one belongs to here.
fn assemble(usage: &Arc<Usage>, config: &lua::Config) -> Result<Registry, String> {
    let settings = &config.settings;
    let registry = Registry::new().usage(Arc::clone(usage));
    let registry = lua::register_items(registry, config)?;
    let env = freedesktop::Env::from_process();
    // The terminal is chosen once, by the plugin that knows about desktops,
    // and handed to the shell plugin as a function: plugins never depend on
    // each other.
    let terminal = freedesktop::terminal_wrapper(&env, settings.terminal.as_deref());
    let registry = freedesktop::register(
        registry,
        env,
        &freedesktop::Settings {
            terminal: settings.terminal.clone(),
            opener: settings.opener.clone(),
        },
    )?;
    let registry = shell::register(
        registry,
        shell::Settings {
            terminal,
            shell: None,
        },
    )?;
    let mut files = filesystem::Settings::new(paths::home());
    if let Some(roots) = &settings.file_roots {
        files.roots = roots.iter().map(PathBuf::from).collect();
    }
    files.extra_ignore = settings.ignore.clone();
    let registry = filesystem::register(registry, files)?;
    // The script's rules are listed after the built-in actions. Nothing else
    // depends on this order: replacing and defaults are declared.
    let registry = registry
        .adapter(Arc::new(AppsAdapter))
        .adapter(Arc::new(FilesAdapter))
        .adapter(Arc::new(CommandsAdapter));
    // Prefixes are registered by providers; the script may rebind or remove
    // them once every provider is in (a clash or unknown name fails the build).
    let registry = registry.rebind_prefixes(settings.prefixes.clone())?;
    Ok(lua::register_actions(registry, config))
}

fn lock(path: &std::path::Path) -> Result<Option<File>, String> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(format!("cannot lock: {e}")),
        }
    }
}
