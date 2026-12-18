//! How often each item has been acted on, so the things you use most come
//! first. Generic: it knows item ids and nothing about what they are.
//!
//! The counts live in one small JSON file whose location the binary passes
//! in (the core never reads XDG variables). A missing or unreadable file
//! means "start fresh"; `manifold doctor` says so.

use crate::protocol::{Check, CheckState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// The most a usage count can add to a match score. Fuzzy scores for a good
/// match are a few dozen to a few hundred points, so usage breaks ties and
/// nudges close calls but never lets a poor match beat a good one.
const MAX_BOOST: f64 = 32.0;
const BOOST_PER_E_FOLD: f64 = 6.0;

#[derive(Default)]
pub struct Usage {
    path: Option<PathBuf>,
    counts: Mutex<HashMap<String, u64>>,
    problem: Mutex<Option<String>>,
    /// Held while counting and saving, so saves happen one at a time and the
    /// last one holds the latest counts (see [`crate::persist`]).
    writer: Mutex<()>,
}

impl Usage {
    /// Counts kept in memory only (tests, or no state directory).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Counts stored at `path`, loading what is there.
    pub fn persistent(path: PathBuf) -> Self {
        let mut problem = None;
        let counts = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Stored>(&text) {
                Ok(stored) => stored.counts,
                Err(e) => {
                    problem = Some(format!(
                        "{} is unreadable ({e}); starting fresh",
                        path.display()
                    ));
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => {
                problem = Some(format!(
                    "cannot read {}: {e}; starting fresh",
                    path.display()
                ));
                HashMap::new()
            }
        };
        Usage {
            path: Some(path),
            counts: Mutex::new(counts),
            problem: Mutex::new(problem),
            writer: Mutex::new(()),
        }
    }

    pub fn count(&self, id: &str) -> u64 {
        lock(&self.counts).get(id).copied().unwrap_or(0)
    }

    /// Points added to a match score for this item.
    pub fn boost(&self, id: &str) -> u32 {
        let n = self.count(id) as f64;
        (BOOST_PER_E_FOLD * (1.0 + n).ln()).min(MAX_BOOST).round() as u32
    }

    /// Note one use and save. A failed save is remembered for `doctor`; it
    /// never fails the action that was just carried out.
    pub fn record(&self, id: &str) {
        // Count and save under one lock: two acts at once cannot save out of
        // order, so an older snapshot never overwrites a newer one.
        let _one_writer = lock(&self.writer);
        let snapshot = {
            let mut counts = lock(&self.counts);
            *counts.entry(id.to_string()).or_insert(0) += 1;
            Stored {
                counts: counts.clone(),
            }
        };
        let Some(path) = &self.path else { return };
        let result = save(path, &snapshot);
        *lock(&self.problem) = result
            .err()
            .map(|e| format!("cannot save {}: {e}", path.display()));
    }

    pub fn diagnose(&self) -> Check {
        let detail = self.path.as_ref().map_or_else(
            || "kept in memory only".to_string(),
            |p| p.display().to_string(),
        );
        match lock(&self.problem).clone() {
            None => Check::ok("usage", detail),
            Some(problem) => Check {
                name: "usage".into(),
                state: CheckState::Degraded,
                detail: problem,
                cost: Some("ranking by how often you use things may start over".into()),
            },
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Stored {
    #[serde(default)]
    counts: HashMap<String, u64>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn save(path: &std::path::Path, stored: &Stored) -> std::io::Result<()> {
    crate::persist::write_atomic(
        path,
        &serde_json::to_vec(stored).map_err(std::io::Error::other)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_grows_slowly_and_is_capped() {
        let u = Usage::in_memory();
        assert_eq!(u.boost("a"), 0);
        u.record("a");
        let one = u.boost("a");
        for _ in 0..9 {
            u.record("a");
        }
        let ten = u.boost("a");
        for _ in 0..100_000 {
            u.record("b");
        }
        assert!(0 < one && one < ten, "{one} {ten}");
        assert_eq!(u.boost("b"), MAX_BOOST as u32);
    }

    #[test]
    fn counts_survive_a_restart_and_corrupt_files_start_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/usage.json");
        let u = Usage::persistent(path.clone());
        u.record("x");
        u.record("x");
        assert_eq!(Usage::persistent(path.clone()).count("x"), 2);

        std::fs::write(&path, "not json").unwrap();
        let fresh = Usage::persistent(path);
        assert_eq!(fresh.count("x"), 0);
        assert_eq!(fresh.diagnose().state, CheckState::Degraded);
    }
}
