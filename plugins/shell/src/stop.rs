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

/// Whether anything is still in the process group `pid` led, whether or not
/// the leader is: a shell can leave on SIGTERM while a child ignores it.
/// (A group that has no members cannot be signalled, and its id is not reused
/// while it has any.)
fn group_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::kill(-(pid as i32), 0) == 0 }
}

fn signal_group(pid: u32, signal: i32) {
    // SAFETY: kill(2) with a negative pid signals a process group; the pid is
    // that of a child we started and have not yet reaped (we only signal runs
    // the store still shows as running).
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

/// Ask a running run to stop. Returns at once; a watcher thread escalates to
/// SIGKILL if anything in its process group is still there after [`GRACE`],
/// even when the shell itself has already gone.
pub fn stop(store: &Arc<Store>, id: &str) -> Result<(), String> {
    let pid = store.request_stop(id)?;
    signal_group(pid, libc::SIGTERM);
    std::thread::spawn(move || {
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if !group_alive(pid) {
                return;
            }
            std::thread::sleep(POLL);
        }
        if group_alive(pid) {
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
    while Instant::now() < deadline && pids.iter().any(|(_, pid)| group_alive(*pid)) {
        std::thread::sleep(POLL);
    }
    for (_, pid) in pids {
        if group_alive(pid) {
            signal_group(pid, libc::SIGKILL);
        }
    }
}
