//! The runs of commands: what an invocation is, while the daemon lives.
//!
//! An invocation is brought into being by the action that starts it, so no
//! provider discovered it; this store is what the provider answers from. It
//! keeps every running invocation and the most recent ended ones. Nothing
//! here is written to disk.

use manifold_domains::commands::state;
use std::process::ExitStatus;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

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
    pub state: &'static str,
    pub exit_code: Option<i32>,
    pub started: u64,
    pub ended: Option<u64>,
}

pub struct Store {
    /// Distinguishes this daemon's ids from an earlier daemon's.
    epoch: u64,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    runs: Vec<Run>,
}

impl Inner {
    /// Forget the oldest ended runs beyond the limit.
    fn forget_old(&mut self) {
        let ended = self.runs.iter().filter(|r| r.ended.is_some()).count();
        for _ in KEEP_ENDED..ended {
            if let Some(at) = self.runs.iter().position(|r| r.ended.is_some()) {
                self.runs.remove(at);
            }
        }
    }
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
        Store {
            epoch: now(),
            inner: Mutex::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a run that has just started; returns its id.
    pub fn start(&self, line: &str, via: &str, pid: u32) -> String {
        let mut inner = self.lock();
        inner.next += 1;
        let n = inner.next;
        let id = format!("run:{}-{n}", self.epoch);
        inner.runs.push(Run {
            id: id.clone(),
            n,
            line: line.into(),
            via: via.into(),
            pid,
            state: state::RUNNING,
            exit_code: None,
            started: now(),
            ended: None,
        });
        inner.forget_old();
        id
    }

    /// The process ended with `status`.
    pub fn finish(&self, id: &str, status: ExitStatus) {
        let mut inner = self.lock();
        if let Some(run) = inner.runs.iter_mut().find(|r| r.id == id) {
            run.exit_code = status.code();
            run.ended = Some(now());
            if run.state == state::RUNNING {
                run.state = if status.success() {
                    state::EXITED
                } else {
                    state::FAILED
                };
            }
        }
        inner.forget_old();
    }

    pub fn get(&self, id: &str) -> Option<Run> {
        self.lock().runs.iter().find(|r| r.id == id).cloned()
    }

    /// Running first, then ended, each newest first.
    pub fn all(&self) -> Vec<Run> {
        let mut runs = self.lock().runs.clone();
        runs.sort_by_key(|r| std::cmp::Reverse((r.ended.is_none(), r.n)));
        runs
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
        let first = store.start("sleep", "run", 1);
        for n in 0..(KEEP_ENDED + 20) {
            let id = store.start(&format!("c{n}"), "run", 2);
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
        let ok = store.start("a", "run", 1);
        let bad = store.start("b", "run", 1);
        let killed = store.start("c", "run", 1);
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
