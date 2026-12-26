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
/// `started` is when the leader started: once the group is empty its number
/// may belong to an unrelated process (or group), and that is not "alive".
fn group_alive(pid: u32, started: u64) -> bool {
    manifold_core::signal::group_has_member(pid, started)
}

/// Signal the process group `pid` led, if it still has a member that belongs
/// to it (see [`manifold_core::signal::kill_group_of`]). A group that is
/// already gone is not a failure (that is what was wanted); anything else
/// (permission, a pid that is not a process group) is.
fn signal_group(pid: u32, started: u64, signal: i32) -> Result<(), String> {
    let Err(error) = manifold_core::signal::kill_group_of(pid, started, signal) else {
        return Ok(());
    };
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(format!("could not signal process group {pid}: {error}"))
    }
}

/// Ask a running run to stop. Returns at once; a watcher thread escalates to
/// SIGKILL if anything in its process group is still there after [`GRACE`],
/// even when the shell itself has already gone. A run that has ended and left
/// nothing running (what held its output has gone, or lives in another
/// session) has nothing to stop, and the answer says so; nothing is signalled.
pub fn stop(store: &Arc<Store>, id: &str) -> Result<(), String> {
    let (pid, started) = store.request_stop(id)?;
    if !group_alive(pid, started) {
        return Err("nothing is left to stop: the processes it started have ended".into());
    }
    signal_group(pid, started, libc::SIGTERM)?;
    let store = Arc::clone(store);
    std::thread::spawn(move || {
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if !group_alive(pid, started) {
                return;
            }
            std::thread::sleep(POLL);
        }
        if let Err(problem) = signal_group(pid, started, libc::SIGKILL) {
            store.note_problem(problem);
        }
    });
    Ok(())
}

/// Called when the daemon exits: runs that hold a pipe to it (the ones that
/// show output, until the pipe is closed, even after their shell has ended)
/// cannot outlive it, so stop them the same way, waiting up to [`GRACE`] for
/// them to end. Runs started with `run` or `terminal` have no pipe and are left
/// alone. Returns what could not be done (also kept for `doctor`).
pub fn stop_captured(store: &Arc<Store>) -> Vec<String> {
    let ids = store.owned_captured();
    let mut pids = Vec::new();
    let mut problems = Vec::new();
    for id in &ids {
        if let Ok((pid, started)) = store.request_stop(id) {
            match signal_group(pid, started, libc::SIGTERM) {
                Ok(()) => pids.push((id.clone(), pid, started)),
                Err(problem) => problems.push(problem),
            }
        }
    }
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline
        && pids
            .iter()
            .any(|(_, pid, started)| group_alive(*pid, *started))
    {
        std::thread::sleep(POLL);
    }
    for (_, pid, started) in pids {
        if let Err(problem) = signal_group(pid, started, libc::SIGKILL) {
            problems.push(problem);
        }
    }
    for problem in &problems {
        store.note_problem(problem.clone());
    }
    problems
}
