//! Stopping a run: SIGTERM to its process group, SIGKILL three seconds later
//! if it is still there. Every run starts in its own session, so the process
//! group id is the pid and the group holds the shell and what it started (a
//! child that makes its own session escapes).

use crate::store::Store;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a run gets to end after SIGTERM before it is killed.
pub const GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);

fn signal_group(pid: u32, signal: i32) {
    // SAFETY: kill(2) with a negative pid signals a process group; the pid is
    // that of a child we started and have not yet reaped (we only signal runs
    // the store still shows as running).
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

/// Ask a running run to stop. Returns at once; a watcher thread escalates to
/// SIGKILL if it is still running after [`GRACE`].
pub fn stop(store: &Arc<Store>, id: &str) -> Result<(), String> {
    let pid = store.request_stop(id)?;
    signal_group(pid, libc::SIGTERM);
    let (store, id) = (Arc::clone(store), id.to_string());
    std::thread::spawn(move || {
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if !store.is_running(&id) {
                return;
            }
            std::thread::sleep(POLL);
        }
        if store.is_running(&id) {
            signal_group(pid, libc::SIGKILL);
        }
    });
    Ok(())
}

/// Called when the daemon exits: runs that hold a pipe to it (the ones that
/// show output) cannot outlive it, so stop them the same way, waiting up to
/// [`GRACE`] for them to end. Runs started with `run` or `terminal` have no
/// pipe and are left alone.
pub fn stop_captured(store: &Arc<Store>) {
    let ids = store.running_captured();
    let mut pids = Vec::new();
    for id in &ids {
        if let Ok(pid) = store.request_stop(id) {
            signal_group(pid, libc::SIGTERM);
            pids.push((id.clone(), pid));
        }
    }
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && pids.iter().any(|(id, _)| store.is_running(id)) {
        std::thread::sleep(POLL);
    }
    for (id, pid) in pids {
        if store.is_running(&id) {
            signal_group(pid, libc::SIGKILL);
        }
    }
}
