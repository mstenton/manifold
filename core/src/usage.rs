//! How much each item is used, so the things you use most come first.
//! Generic: it knows item ids and nothing about what they are.
//!
//! Use is *frecency*: each id keeps `(f, t)`, a decayed count and the time of
//! its last use. A use at `now` makes `f = f * 0.5^((now - t) / H) + 1`, and
//! reading applies the same decay, so use that is old fades while recent use
//! counts in full. `H`, the half-life, is [`HALF_LIFE`]: 30 days.
//!
//! The entries live in one small JSON file whose location the binary passes
//! in (the core never reads XDG variables): `{"version":2,"entries":{id:
//! {"f":..,"t":..}}}`. A 0.2 file (`{"counts":{id: n}}`) is read as `f = n` at
//! the file's modification time, so nothing is penalised against anything
//! else on day one, and is rewritten as version 2 on the next use. A missing
//! or unreadable file means "start fresh"; `manifold doctor` says so.

use crate::protocol::{Check, CheckState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// How long it takes a use to count for half as much, in seconds (30 days).
pub const HALF_LIFE: f64 = 30.0 * 24.0 * 3600.0;

/// The saved form of one id: decayed count `f` as of time `t` (Unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct Entry {
    f: f64,
    t: u64,
}

impl Entry {
    /// What the count has decayed to by `now`.
    fn at(&self, now: u64) -> f64 {
        let age = now.saturating_sub(self.t) as f64;
        self.f * 0.5_f64.powf(age / HALF_LIFE)
    }
}

#[derive(Default)]
pub struct Usage {
    path: Option<PathBuf>,
    entries: Mutex<HashMap<String, Entry>>,
    problem: Mutex<Option<String>>,
    /// Held while counting and saving, so saves happen one at a time and the
    /// last one holds the latest counts (see [`crate::persist`]).
    writer: Mutex<()>,
    /// Ids that must never be counted or saved (see [`Usage::ignoring`]).
    ignored: Option<fn(&str) -> bool>,
    /// Where "now" comes from; `None` is the system clock (see
    /// [`Usage::with_clock`]).
    clock: Option<fn() -> u64>,
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Usage {
    /// Use kept in memory only (tests, or no state directory).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Use stored at `path`, loading what is there (version 2, or a 0.2 file
    /// of plain counts).
    pub fn persistent(path: PathBuf) -> Self {
        let mut problem = None;
        let entries = match crate::persist::read_private(&path) {
            Ok(text) => match serde_json::from_str::<Stored>(&text) {
                Ok(stored) => stored.into_entries(|| modified(&path)),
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
            entries: Mutex::new(entries),
            problem: Mutex::new(problem),
            writer: Mutex::new(()),
            ignored: None,
            clock: None,
        }
    }

    /// Read "now" from `clock` instead of the system clock, so a test can
    /// freeze the decay of use and compare complete rankings across versions.
    pub fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = Some(clock);
        self
    }

    fn current(&self) -> u64 {
        self.clock.map_or_else(now, |clock| clock())
    }

    /// Never count or save ids for which `ignored` is true, and drop any such
    /// ids already in the file (rewriting it at once, so they leave the disk).
    /// For ids that carry something private; the core does not know which.
    pub fn ignoring(mut self, ignored: fn(&str) -> bool) -> Self {
        self.ignored = Some(ignored);
        let _one_writer = lock(&self.writer);
        let snapshot = {
            let mut entries = lock(&self.entries);
            let before = entries.len();
            entries.retain(|id, _| !ignored(id));
            (entries.len() != before).then(|| Stored::from_entries(&entries))
        };
        if let (Some(snapshot), Some(path)) = (snapshot, &self.path) {
            let result = save(path, &snapshot);
            *lock(&self.problem) = result
                .err()
                .map(|e| format!("cannot save {}: {e}", path.display()));
        }
        drop(_one_writer);
        self
    }

    /// How much this id is used now: its decayed count (0 if never used).
    pub fn frecency(&self, id: &str) -> f64 {
        self.frecency_at(id, self.current())
    }

    /// [`frecency`](Self::frecency) as of `now` (Unix seconds).
    pub fn frecency_at(&self, id: &str, now: u64) -> f64 {
        lock(&self.entries).get(id).map_or(0.0, |e| e.at(now))
    }

    /// The ids with the most use now, best first, at most `limit` (ties by id).
    pub fn most_used(&self, limit: usize) -> Vec<String> {
        let now = self.current();
        let mut all: Vec<(f64, String)> = lock(&self.entries)
            .iter()
            .map(|(id, e)| (e.at(now), id.clone()))
            .filter(|(f, _)| *f > 0.0)
            .collect();
        all.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        all.truncate(limit);
        all.into_iter().map(|(_, id)| id).collect()
    }

    /// How many entries are held (for `doctor`).
    pub fn entries(&self) -> usize {
        lock(&self.entries).len()
    }

    /// Note one use now and save. A failed save is remembered for `doctor`;
    /// it never fails the action that was just carried out.
    pub fn record(&self, id: &str) {
        self.record_at(id, self.current());
    }

    /// [`record`](Self::record) at a given time (Unix seconds).
    pub fn record_at(&self, id: &str, now: u64) {
        if self.ignored.is_some_and(|ignored| ignored(id)) {
            return;
        }
        // Count and save under one lock: two acts at once cannot save out of
        // order, so an older snapshot never overwrites a newer one.
        let _one_writer = lock(&self.writer);
        let snapshot = {
            let mut entries = lock(&self.entries);
            let entry = entries
                .entry(id.to_string())
                .or_insert(Entry { f: 0.0, t: now });
            // A time before the last use (a clock set back) counts as "now":
            // use never decays backwards.
            let t = now.max(entry.t);
            *entry = Entry {
                f: entry.at(t) + 1.0,
                t,
            };
            Stored::from_entries(&entries)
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

/// The file: version 2 has `entries`; a 0.2 file has only `counts`.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Stored {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    entries: HashMap<String, Entry>,
    /// Only read, from a 0.2 file.
    #[serde(default, skip_serializing)]
    counts: HashMap<String, u64>,
}

impl Stored {
    fn from_entries(entries: &HashMap<String, Entry>) -> Self {
        Stored {
            version: Some(2),
            entries: entries.clone(),
            counts: HashMap::new(),
        }
    }

    /// The entries this file holds; old plain counts become `f = count` at
    /// `when()` (the file's modification time).
    fn into_entries(self, when: impl FnOnce() -> u64) -> HashMap<String, Entry> {
        let mut entries = self.entries;
        if !self.counts.is_empty() {
            let t = when();
            for (id, n) in self.counts {
                entries.entry(id).or_insert(Entry { f: n as f64, t });
            }
        }
        entries
    }
}

/// When the file was last written, in Unix seconds (now, if unknown).
fn modified(path: &std::path::Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(now, |d| d.as_secs())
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

    const DAY: u64 = 24 * 3600;

    fn private(id: &str) -> bool {
        id.starts_with("secret:")
    }

    #[test]
    fn ignored_ids_are_never_counted_or_saved_and_old_ones_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(
            &path,
            r#"{"counts":{"secret:old":4,"app:a":2,"secret:other":1}}"#,
        )
        .unwrap();
        let u = Usage::persistent(path.clone()).ignoring(private);
        // Gone from the disk at once, not only from memory.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret"), "{text}");
        assert!((u.frecency("secret:old") - 0.0).abs() < 1e-9);
        assert!((u.frecency("app:a") - 2.0).abs() < 0.01);
        u.record("secret:new");
        u.record("app:b");
        assert_eq!(u.frecency("secret:new"), 0.0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret") && text.contains("app:b"), "{text}");
    }

    #[test]
    fn a_file_with_nothing_to_drop_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        let text = "{\"counts\":{\"app:a\":2}}  ";
        std::fs::write(&path, text).unwrap();
        Usage::persistent(path.clone()).ignoring(private);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn a_use_counts_one_and_fades_by_half_every_half_life() {
        let u = Usage::in_memory();
        let t0 = 1_000_000_000;
        u.record_at("a", t0);
        assert!((u.frecency_at("a", t0) - 1.0).abs() < 1e-9);
        let month = (HALF_LIFE as u64) + t0;
        assert!((u.frecency_at("a", month) - 0.5).abs() < 1e-6);
        assert!((u.frecency_at("a", t0 + 2 * HALF_LIFE as u64) - 0.25).abs() < 1e-6);
        // A second use a month later: f = 0.5 + 1.
        u.record_at("a", month);
        assert!((u.frecency_at("a", month) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn old_heavy_use_stops_outranking_recent_use() {
        let u = Usage::in_memory();
        let now = 1_900_000_000;
        // 100 uses a year ago, against 3 uses this week.
        for _ in 0..100 {
            u.record_at("old", now - 365 * DAY);
        }
        for d in [6, 3, 1] {
            u.record_at("recent", now - d * DAY);
        }
        let (old, recent) = (u.frecency_at("old", now), u.frecency_at("recent", now));
        assert!(old < 0.1, "{old}");
        assert!(recent > 2.0, "{recent}");
        assert!(crate::rank::use_points_f(recent) > crate::rank::use_points_f(old));
    }

    #[test]
    fn a_clock_set_back_does_not_make_use_grow() {
        let u = Usage::in_memory();
        u.record_at("a", 2_000_000_000);
        u.record_at("a", 1_000_000_000);
        assert!((u.frecency_at("a", 2_000_000_000) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn version_2_survives_a_restart_and_corrupt_files_start_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/usage.json");
        let u = Usage::persistent(path.clone());
        u.record("x");
        u.record("x");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"version\":2") && text.contains("\"entries\""),
            "{text}"
        );
        assert!(!text.contains("counts"), "{text}");
        assert!((Usage::persistent(path.clone()).frecency("x") - 2.0).abs() < 0.01);

        std::fs::write(&path, "not json").unwrap();
        let fresh = Usage::persistent(path);
        assert_eq!(fresh.frecency("x"), 0.0);
        assert_eq!(fresh.diagnose().state, CheckState::Degraded);
    }

    #[test]
    fn a_0_2_file_migrates_at_its_modification_time_and_is_rewritten_on_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, r#"{"counts":{"app:a":7,"app:b":1}}"#).unwrap();
        // Make the file look a month old.
        let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * DAY);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(month_ago)
            .unwrap();
        let u = Usage::persistent(path.clone());
        // 7 uses a month ago are worth about 3.5 now; nothing is lost, nothing is full.
        let a = u.frecency("app:a");
        assert!((a - 3.5).abs() < 0.1, "{a}");
        assert_eq!(u.entries(), 2);
        // Untouched until a use...
        assert!(std::fs::read_to_string(&path).unwrap().contains("counts"));
        u.record("app:b");
        // ...then rewritten as version 2, keeping the migrated entries.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"version\":2") && !text.contains("counts"),
            "{text}"
        );
        assert!(text.contains("app:a"));
    }
}
