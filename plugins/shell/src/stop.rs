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

/// Signal the process group `pid` led. A group that is already gone is not a
/// failure (that is what was wanted); anything else (permission, a bad pid) is.
fn signal_group(pid: u32, signal: i32) -> Result<(), String> {
    // kill(-0) is the caller's own group and kill(-1) is every process the user
    // owns: neither is ever a run's group.
    let group = i32::try_from(pid)
        .ok()
        .filter(|g| *g > 1)
        .ok_or_else(|| format!("pid {pid} is not a process group"))?;
    // SAFETY: kill(2) with a negative pid signals a process group; the pid is
    // that of a child we started, and its group is only signalled while the
    // store shows the run as running or its pipe as still open.
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(format!("could not signal process group {pid}: {error}"))
    }
}

/// Ask a running run to stop. Returns at once; a watcher thread escalates to
/// SIGKILL if anything in its process group is still there after [`GRACE`],
/// even when the shell itself has already gone.
pub fn stop(store: &Arc<Store>, id: &str) -> Result<(), String> {
    let pid = store.request_stop(id)?;
    signal_group(pid, libc::SIGTERM)?;
    let store = Arc::clone(store);
    std::thread::spawn(move || {
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if !group_alive(pid) {
                return;
            }
            std::thread::sleep(POLL);
        }
        if group_alive(pid)
            && let Err(problem) = signal_group(pid, libc::SIGKILL)
        {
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
        if let Ok(pid) = store.request_stop(id) {
            match signal_group(pid, libc::SIGTERM) {
                Ok(()) => pids.push((id.clone(), pid)),
                Err(problem) => problems.push(problem),
            }
        }
    }
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && pids.iter().any(|(_, pid)| group_alive(*pid)) {
        std::thread::sleep(POLL);
    }
    for (_, pid) in pids {
        if group_alive(pid)
            && let Err(problem) = signal_group(pid, libc::SIGKILL)
        {
            problems.push(problem);
        }
    }
    for problem in &problems {
        store.note_problem(problem.clone());
    }
    problems
}
