//! `manifold daemon`: the service. This is the one place that decides what
//! is registered with the core.

use crate::{identity, paths};
use manifold_core::{Registry, Usage, server};
use manifold_domains::apps::AppsAdapter;
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem as filesystem;
use manifold_plugin_freedesktop as freedesktop;
use std::fs::{File, OpenOptions, TryLockError};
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

    let registry = registry();
    let listener = server::bind(&dir).map_err(|e| format!("cannot bind socket: {e}"))?;
    let result = server::serve(registry, identity::server_info(), listener);
    drop(lock);
    result.map_err(|e| format!("server stopped: {e}"))
}

/// What this daemon is made of. The one place that names plugins: the core
/// knows none of them, and plugins know nothing of each other.
fn registry() -> Registry {
    let usage = paths::usage_file().map_or_else(Usage::in_memory, Usage::persistent);
    let registry = Registry::new().usage(usage);
    let registry = freedesktop::register(
        registry,
        freedesktop::Env::from_process(),
        &freedesktop::Settings::default(),
    );
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|h| h.is_absolute());
    let registry = filesystem::register(registry, filesystem::Settings::new(home));
    registry
        .adapter(Arc::new(AppsAdapter))
        .adapter(Arc::new(FilesAdapter))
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
