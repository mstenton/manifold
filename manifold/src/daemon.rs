//! `manifold daemon`: the service. This is the one place that decides what
//! is registered with the core. In this build nothing is.

use crate::{identity, paths};
use manifold_core::{Registry, server};
use std::fs::{File, OpenOptions, TryLockError};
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

    let registry = Registry::new();
    let listener = server::bind(&dir).map_err(|e| format!("cannot bind socket: {e}"))?;
    let result = server::serve(registry, identity::server_info(), listener);
    drop(lock);
    result.map_err(|e| format!("server stopped: {e}"))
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
