//! The runs of commands: what an invocation is, while the daemon lives.
//!
//! An invocation is brought into being by the action that starts it, so no
//! provider discovered it; this store is what the provider answers from. It
//! keeps every running invocation and the most recent ended ones. Nothing
//! here is written to disk.

use crate::capture::Capture;
use crate::history::History;
use manifold_core::Bell;
use manifold_domains::commands::state;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

fn ring(bell: &Mutex<Option<Bell>>) {
    // Cloned out so nothing is rung with the lock held.
    let bell = bell.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(bell) = bell {
        bell.ring();
    }
}

/// How many ended invocations are remembered (running ones are always kept).
pub const KEEP_ENDED: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The id of the invocation item.
    pub id: String,
    /// Orders runs (higher is newer).
    pub n: u64,
    pub line: String,
    /// The action that started it (`run`, `terminal`).
    pub via: String,
    pub pid: u32,
    /// When the leader started (clock ticks since boot, read from `/proc` as
    /// the run was recorded). The group `pid` led is only signalled while a
    /// process that could belong to it is alive (see [`manifold_core::signal`]):
    /// once it is empty the number may belong to a stranger.
    pub leader_start: Option<u64>,
    pub state: &'static str,
    pub exit_code: Option<i32>,
    pub started: u64,
    pub ended: Option<u64>,
    /// Whether its output was captured (only `show` runs).
    pub captured: bool,
    /// The shell has ended but something it started still holds the pipe its
    /// output is read from, so the run's process group is still owned and can
    /// still be stopped. Set when the run is read; history still shows it ended.
    pub holds_output: bool,
    /// A stop was asked for: the end counts as `stopped`.
    stopping: bool,
}

pub struct Store {
    /// Rung when a run starts, ends or lets go of its output pipe (what a
    /// watcher of runs wants to hear); handed over by the provider.
    bell: Arc<Mutex<Option<Bell>>>,
    /// Names this store, and so this daemon's runs: random, never reused by
    /// another store even when it starts in the same second. Part of every run
    /// id, which clients must treat as opaque.
    incarnation: String,
    inner: Mutex<Inner>,
    history: History,
}

#[derive(Default)]
struct Inner {
    next: u64,
    runs: Vec<Run>,
    captures: Vec<(String, Arc<Capture>)>,
    /// Things that went wrong that no caller was in a position to hear (a
    /// failed wait or signal), newest last; shown by `doctor`.
    problems: Vec<String>,
}

/// How many problems are kept.
const KEEP_PROBLEMS: usize = 20;

impl Inner {
    fn note(&mut self, problem: String) {
        self.problems.push(problem);
        let extra = self.problems.len().saturating_sub(KEEP_PROBLEMS);
        self.problems.drain(..extra);
    }

    /// Whether this run's output pipe is still open.
    fn holds(&self, id: &str) -> bool {
        self.captures
            .iter()
            .any(|(c, capture)| c == id && !capture.is_complete())
    }

    /// Forget the oldest ended runs beyond the limit. A run that still holds
    /// its pipe is not ended for this purpose: its group is still owned.
    fn forget_old(&mut self) {
        let forgettable = |inner: &Inner, r: &Run| r.ended.is_some() && !inner.holds(&r.id);
        let ended = self.runs.iter().filter(|r| forgettable(self, r)).count();
        for _ in KEEP_ENDED..ended {
            if let Some(at) = self.runs.iter().position(|r| forgettable(self, r)) {
                let gone = self.runs.remove(at);
                self.captures.retain(|(id, _)| *id != gone.id);
            }
        }
    }
}

/// 64 random bits (from the system, else from the clock, the process and an
/// address) mixed with the clock, as sixteen hex digits.
fn incarnation(clock: u64) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut bytes = [0u8; 8];
    let from_system = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    let mut mixer = std::collections::hash_map::RandomState::new().build_hasher();
    mixer.write_u64(clock);
    mixer.write_u32(std::process::id());
    mixer.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    if from_system {
        mixer.write(&bytes);
    }
    format!("{:016x}", mixer.finish())
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub fn new() -> Self {
        Self::with_history(History::in_memory())
    }

    /// A store whose history is kept in the file at `path`.
    pub fn persistent(path: std::path::PathBuf) -> Self {
        Self::with_history(History::persistent(path))
    }

    fn with_history(history: History) -> Self {
        Self::with_clock(history, now())
    }

    /// A store that believes it is second `clock`. Whatever the clock says, the
    /// incarnation differs from every other store's (a test can hold the clock
    /// still and show that two daemon starts in one second do not share ids).
    #[doc(hidden)]
    pub fn at_clock(clock: u64) -> Self {
        Self::with_clock(History::in_memory(), clock)
    }

    fn with_clock(history: History, clock: u64) -> Self {
        Store {
            incarnation: incarnation(clock),
            inner: Mutex::default(),
            history,
            bell: Arc::default(),
        }
    }

    /// Keep the bell the core handed over; the new provider after a reload
    /// hands over the new one (the store outlives a reload).
    pub fn set_bell(&self, bell: Bell) {
        *self.bell.lock().unwrap_or_else(|e| e.into_inner()) = Some(bell);
    }

    /// Tell the core that something about the runs changed.
    fn ring(&self) {
        ring(&self.bell);
    }

    /// The commands run so far, across restarts.
    pub fn history(&self) -> &History {
        &self.history
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a run that has just started; returns its id.
    pub fn start(&self, line: &str, via: &str, pid: u32, capture: Option<Arc<Capture>>) -> String {
        let mut inner = self.lock();
        inner.next += 1;
        let n = inner.next;
        let id = format!("run:{}-{n}", self.incarnation);
        inner.runs.push(Run {
            id: id.clone(),
            n,
            line: line.into(),
            via: via.into(),
            pid,
            leader_start: manifold_core::signal::start_ticks(pid),
            state: state::RUNNING,
            exit_code: None,
            started: now(),
            ended: None,
            captured: capture.is_some(),
            holds_output: false,
            stopping: false,
        });
        if let Some(capture) = &capture {
            inner.captures.push((id.clone(), Arc::clone(capture)));
        }
        inner.forget_old();
        drop(inner);
        if let Some(capture) = capture {
            // The run's own text changes when the pipe it holds closes.
            let bell = Arc::clone(&self.bell);
            capture.when_complete(move || ring(&bell));
        }
        self.ring();
        id
    }

    /// The process ended with `status`.
    pub fn finish(&self, id: &str, status: ExitStatus) {
        let mut inner = self.lock();
        if let Some(run) = inner.runs.iter_mut().find(|r| r.id == id) {
            run.exit_code = status.code();
            run.ended = Some(now());
            if run.state == state::RUNNING {
                run.state = if run.stopping {
                    state::STOPPED
                } else if status.success() {
                    state::EXITED
                } else {
                    state::FAILED
                };
            }
        }
        inner.forget_old();
        drop(inner);
        self.ring();
    }

    /// The shell could not be waited for: the run is over, how it ended is not
    /// known, and `doctor` says why.
    pub fn finish_unknown(&self, id: &str, reason: &str) {
        let mut inner = self.lock();
        let mut line = None;
        if let Some(run) = inner.runs.iter_mut().find(|r| r.id == id) {
            run.ended = Some(now());
            run.exit_code = None;
            if run.state == state::RUNNING {
                run.state = state::FAILED;
            }
            line = Some(run.line.clone());
        }
        if let Some(line) = line {
            inner.note(format!("could not wait for `{line}`: {reason}"));
        }
        inner.forget_old();
        drop(inner);
        self.ring();
    }

    /// Remember something that went wrong, for `doctor`.
    pub fn note_problem(&self, problem: String) {
        self.lock().note(problem);
    }

    /// What has gone wrong that nobody was told at the time, oldest first.
    pub fn problems(&self) -> Vec<String> {
        self.lock().problems.clone()
    }

    /// Ask for a stop: a running run is marked so that its end counts as
    /// `stopped`, and its process group id (its pid, it leads its own session)
    /// is returned. A run whose shell has ended but whose output pipe is still
    /// held can be stopped too (what it left running is the group's), and keeps
    /// the state it ended in. An error says why it cannot be stopped.
    pub fn request_stop(&self, id: &str) -> Result<(u32, u64), String> {
        let mut inner = self.lock();
        let holds = inner.holds(id);
        let run = inner
            .runs
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or("no such run")?;
        if run.ended.is_some() && !holds {
            return Err(format!("that run already ended ({})", run.state));
        }
        let started = run.leader_start.ok_or_else(|| {
            format!(
                "cannot tell which processes belong to the run (pid {}), so none is signalled",
                run.pid
            )
        })?;
        if run.ended.is_none() {
            run.stopping = true;
        }
        Ok((run.pid, started))
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.lock()
            .runs
            .iter()
            .any(|r| r.id == id && r.ended.is_none())
    }

    pub fn capture(&self, id: &str) -> Option<Arc<Capture>> {
        self.lock()
            .captures
            .iter()
            .find(|(c, _)| c == id)
            .map(|(_, c)| Arc::clone(c))
    }

    /// The runs that hold a pipe to the daemon: captured, and the pipe is still
    /// open, whether or not the shell has ended (a child it left running can
    /// hold it). They cannot outlive the daemon, so it stops them when it exits.
    pub fn owned_captured(&self) -> Vec<String> {
        let inner = self.lock();
        inner
            .runs
            .iter()
            .filter(|r| inner.holds(&r.id))
            .map(|r| r.id.clone())
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Run> {
        let inner = self.lock();
        inner.runs.iter().find(|r| r.id == id).map(|r| Run {
            holds_output: r.ended.is_some() && inner.holds(&r.id),
            ..r.clone()
        })
    }

    /// Running first, then ended, each newest first.
    pub fn all(&self) -> Vec<Run> {
        let inner = self.lock();
        let mut runs: Vec<Run> = inner
            .runs
            .iter()
            .map(|r| Run {
                holds_output: r.ended.is_some() && inner.holds(&r.id),
                ..r.clone()
            })
            .collect();
        drop(inner);
        runs.sort_by_key(|r| std::cmp::Reverse((r.ended.is_none(), r.n)));
        runs
    }

    /// How many runs are running now.
    pub fn counts_running(&self) -> usize {
        self.counts().0
    }

    /// Kill the process group of every run, ended or not, at once (SIGKILL):
    /// a run can end while a child in its group lives on. For tests, whose
    /// guards call it when they end, even by panic, so that a failed test
    /// leaves nothing running.
    #[doc(hidden)]
    pub fn kill_all_for_tests(&self) {
        for run in self.all() {
            // Refuses pid 0 and 1 (see `manifold_core::signal`); a refused or
            // already-gone group is nothing to report here.
            let _ = manifold_core::signal::kill_group(run.pid, libc::SIGKILL);
        }
    }

    pub fn counts(&self) -> (usize, usize) {
        let inner = self.lock();
        let running = inner.runs.iter().filter(|r| r.ended.is_none()).count();
        (running, inner.runs.len() - running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn only_the_most_recent_ended_runs_are_kept_and_running_ones_always() {
        let store = Store::new();
        let first = store.start("sleep", "run", 1, None);
        for n in 0..(KEEP_ENDED + 20) {
            let id = store.start(&format!("c{n}"), "run", 2, None);
            store.finish(&id, ExitStatus::from_raw(0));
        }
        let (running, ended) = store.counts();
        assert_eq!((running, ended), (1, KEEP_ENDED));
        assert!(
            store.get(&first).is_some(),
            "a running run is never forgotten"
        );
        let all = store.all();
        assert_eq!(all[0].id, first, "running first");
        assert_eq!(
            all[1].line,
            format!("c{}", KEEP_ENDED + 19),
            "then newest first"
        );
        assert!(
            all.iter().all(|r| r.line != "c0"),
            "the oldest ended ones are gone"
        );
    }

    #[test]
    fn exit_status_decides_exited_or_failed_and_keeps_the_code() {
        let store = Store::new();
        let ok = store.start("a", "run", 1, None);
        let bad = store.start("b", "run", 1, None);
        let killed = store.start("c", "run", 1, None);
        store.finish(&ok, ExitStatus::from_raw(0));
        store.finish(&bad, ExitStatus::from_raw(3 << 8));
        store.finish(&killed, ExitStatus::from_raw(9)); // by signal 9
        let get = |id: &str| store.get(id).unwrap();
        assert_eq!((get(&ok).state, get(&ok).exit_code), ("exited", Some(0)));
        assert_eq!((get(&bad).state, get(&bad).exit_code), ("failed", Some(3)));
        assert_eq!(
            (get(&killed).state, get(&killed).exit_code),
            ("failed", None)
        );
    }
}

#[cfg(test)]
mod incarnation_tests {
    use super::*;

    #[test]
    fn two_stores_with_the_same_clock_share_no_run_ids() {
        let (a, b) = (Store::at_clock(1_000), Store::at_clock(1_000));
        let (first_a, first_b) = (
            a.start("echo a", "run", 1, None),
            b.start("echo b", "run", 1, None),
        );
        assert_ne!(
            first_a, first_b,
            "the counter and the clock agree; the incarnation does not"
        );
        assert!(a.get(&first_b).is_none() && b.get(&first_a).is_none());
        assert_eq!(a.get(&first_a).unwrap().line, "echo a");
        // Still opaque and shaped like a run id.
        assert!(first_a.starts_with("run:") && first_a.ends_with("-1"));
    }
}
