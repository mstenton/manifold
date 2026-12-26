//! The commands you have run, remembered across restarts so you can search
//! and rerun them.
//!
//! One file in the state directory (`commands.json`), written by this
//! process only: saving happens under one lock and is atomic (see
//! [`manifold_core::persist`]). A missing file is an empty history; an
//! unreadable one is too, and `doctor` says so. A line that starts with a
//! space is never remembered (like a shell's `HISTCONTROL=ignorespace`), so
//! `>  secret-command` runs without leaving a trace.

use crate::store::now;
use manifold_core::persist::write_atomic;
use manifold_core::protocol::{Check, CheckState};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

/// How many distinct lines are remembered (the most recently run).
pub const KEEP: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub line: String,
    /// When it was last run (seconds since the epoch).
    pub last: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    #[serde(default)]
    commands: Vec<Entry>,
}

#[derive(Default)]
pub struct History {
    path: Option<PathBuf>,
    /// Newest first.
    entries: Mutex<Vec<Entry>>,
    /// Held while changing and saving, so saves happen one at a time and the
    /// last one holds the latest history.
    writer: Mutex<()>,
    problem: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a line is the kind that is remembered.
pub fn is_remembered(line: &str) -> bool {
    !line.starts_with(' ') && !line.trim().is_empty()
}

impl History {
    /// History kept in memory only (tests, or no state directory).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// History stored at `path`, loading what is there.
    pub fn persistent(path: PathBuf) -> Self {
        let mut problem = None;
        let mut entries = match manifold_core::persist::read_private(&path) {
            Ok(text) => match serde_json::from_str::<Stored>(&text) {
                Ok(stored) => stored.commands,
                Err(e) => {
                    problem = Some(format!(
                        "{} is unreadable ({e}); starting with no history",
                        path.display()
                    ));
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                problem = Some(format!(
                    "cannot read {}: {e}; starting with no history",
                    path.display()
                ));
                Vec::new()
            }
        };
        entries.retain(|e| is_remembered(&e.line));
        entries.truncate(KEEP);
        History {
            path: Some(path),
            entries: Mutex::new(entries),
            writer: Mutex::new(()),
            problem: Mutex::new(problem),
        }
    }

    /// Remember that `line` was just run (unless it starts with a space).
    /// A failed save is remembered for `doctor`; it never fails the run.
    pub fn record(&self, line: &str) {
        if !is_remembered(line) {
            return;
        }
        let _one_writer = lock(&self.writer);
        let snapshot = {
            let mut entries = lock(&self.entries);
            entries.retain(|e| e.line != line);
            entries.insert(
                0,
                Entry {
                    line: line.into(),
                    last: now(),
                },
            );
            entries.truncate(KEEP);
            Stored {
                commands: entries.clone(),
            }
        };
        let Some(path) = &self.path else { return };
        let saved = serde_json::to_vec(&snapshot)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_atomic(path, &bytes));
        *lock(&self.problem) = saved
            .err()
            .map(|e| format!("cannot save {}: {e}", path.display()));
    }

    /// The remembered lines, most recently run first.
    pub fn list(&self) -> Vec<Entry> {
        lock(&self.entries).clone()
    }

    pub fn diagnose(&self) -> Check {
        let n = lock(&self.entries).len();
        let place = self
            .path
            .as_ref()
            .map_or_else(|| "in memory only".to_string(), |p| p.display().to_string());
        match lock(&self.problem).clone() {
            None => Check::ok(
                "command history",
                format!(
                    "{n} command(s), up to {KEEP} kept, in {place} (a line starting with a space is not remembered)"
                ),
            ),
            Some(problem) => Check {
                name: "command history".into(),
                state: CheckState::Degraded,
                detail: problem,
                cost: Some("past commands may not be remembered".into()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(h: &History) -> Vec<String> {
        h.list().into_iter().map(|e| e.line).collect()
    }

    #[test]
    fn lines_are_remembered_newest_first_without_duplicates() {
        let h = History::in_memory();
        for l in ["a", "b", "c", "a"] {
            h.record(l);
        }
        assert_eq!(lines(&h), ["a", "c", "b"]);
    }

    #[test]
    fn a_leading_space_or_a_blank_line_is_not_remembered() {
        let h = History::in_memory();
        for l in [" secret", "  two", "", "   ", "\t"] {
            h.record(l);
        }
        assert!(lines(&h).is_empty());
        h.record("visible ");
        assert_eq!(lines(&h), ["visible "]);
    }

    #[test]
    fn only_the_most_recent_five_hundred_are_kept() {
        let h = History::in_memory();
        for n in 0..(KEEP + 25) {
            h.record(&format!("cmd {n}"));
        }
        let l = lines(&h);
        assert_eq!(l.len(), KEEP);
        assert_eq!(l[0], format!("cmd {}", KEEP + 24));
        assert!(!l.contains(&"cmd 0".to_string()));
    }

    #[test]
    fn history_survives_a_restart_and_a_corrupt_file_starts_empty_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/commands.json");
        let h = History::persistent(path.clone());
        h.record("echo one");
        h.record("echo two");
        h.record(" hidden");
        assert_eq!(
            lines(&History::persistent(path.clone())),
            ["echo two", "echo one"]
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("hidden"), "{on_disk}");

        std::fs::write(&path, "not json").unwrap();
        let fresh = History::persistent(path);
        assert!(fresh.list().is_empty());
        assert_eq!(fresh.diagnose().state, CheckState::Degraded);
        assert!(fresh.diagnose().detail.contains("unreadable"));
    }

    #[test]
    fn a_hand_edited_file_cannot_smuggle_in_a_space_led_line_or_too_many() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.json");
        let commands: Vec<_> = (0..KEEP + 10)
            .map(|n| serde_json::json!({"line": format!("c{n}"), "last": n}))
            .chain([serde_json::json!({"line": " x", "last": 1})])
            .collect();
        std::fs::write(
            &path,
            serde_json::json!({ "commands": commands }).to_string(),
        )
        .unwrap();
        let h = History::persistent(path);
        assert_eq!(h.list().len(), KEEP);
        assert!(h.list().iter().all(|e| !e.line.starts_with(' ')));
    }

    #[test]
    fn concurrent_runs_leave_a_valid_file_with_every_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.json");
        let h = std::sync::Arc::new(History::persistent(path.clone()));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let h = std::sync::Arc::clone(&h);
                std::thread::spawn(move || {
                    for n in 0..20 {
                        h.record(&format!("t{t} n{n}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(History::persistent(path).list().len(), 160);
        assert_eq!(h.diagnose().state, CheckState::Ok);
    }
}
