//! The shared in-memory walk of one root.
//!
//! One background thread walks the root with the `ignore` crate and appends
//! what it finds, in chunks, to an in-memory list. Every query, from every
//! client, filters that same list; nobody re-walks per keystroke and nothing
//! is written to disk.
//!
//! - The first walk starts when the plugin is created. A query that arrives
//!   while it is still running filters what has been found so far and is told
//!   the results are partial.
//! - When a walk finishes it becomes the current list. Once it is older than
//!   `refresh_after`, the next query starts a fresh walk in the background and
//!   keeps answering from the old list until the new one is complete.
//! - The walk is shallow-first (depth 4 or less, then the rest), so even a
//!   partial list holds the places people look first.
//! - It stops early if the plugin is dropped (a reload builds a new one).

use ignore::WalkBuilder;
use ignore::gitignore::Gitignore;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tunables. The defaults are what ships; the rest exist so tests can make
/// the walk slow or small.
#[derive(Debug, Clone)]
pub struct Limits {
    /// A finished walk is reused for this long, then refreshed.
    pub refresh_after: Duration,
    /// Stop filtering and say "partial" after this long on one query.
    pub query_budget: Duration,
    /// Results returned per query (the best ones).
    pub max_results: usize,
    /// A root with more entries than this is cut short and always partial.
    pub max_entries: usize,
    /// Entries appended to the list at a time (tests).
    pub chunk_size: usize,
    /// Pause between chunks (tests, to make the walk observably slow).
    pub chunk_pause: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            refresh_after: Duration::from_secs(60),
            query_budget: Duration::from_millis(1500),
            max_results: 200,
            max_entries: 1_000_000,
            chunk_size: 2048,
            chunk_pause: Duration::ZERO,
        }
    }
}

/// How deep the first, fast pass goes.
const SHALLOW_DEPTH: usize = 4;

pub struct Entry {
    /// Path relative to the root, `/`-separated.
    pub rel: Box<str>,
    pub is_dir: bool,
}

/// One walk, finished or in progress.
///
/// Everything a reader needs to agree on lives in one place, [`Progress`],
/// behind one lock, and only [`Build::publish`] and [`Build::finish`] change
/// it: the chunks found, how many entries that is, and (once, together) how the
/// walk ended.
#[derive(Default)]
struct Build {
    progress: Mutex<Progress>,
    /// Entries the walk could not read (a folder it was not allowed into).
    unreadable: AtomicUsize,
    /// Hashes of every relative path, made on first use (see
    /// [`RootIndex::has`]); only for a finished, untruncated walk.
    paths: std::sync::OnceLock<std::collections::HashSet<u64>>,
}

#[derive(Default)]
struct Progress {
    chunks: Vec<Arc<Vec<Entry>>>,
    /// Entries in `chunks`.
    count: usize,
    /// Set once, when the walk is over.
    ended: Option<Ended>,
}

struct Ended {
    took: Duration,
    /// Stopped at `max_entries`, with entries left out.
    truncated: bool,
}

impl Build {
    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Add a chunk, never going past `max` entries in all. Returns `false` when
    /// some of `chunk` did not fit (the rest is dropped, and the walk should
    /// stop): the limit holds for every chunk, the short last one included, and
    /// whoever else is publishing at the same moment.
    fn publish(&self, mut chunk: Vec<Entry>, max: usize) -> bool {
        let mut progress = self.lock();
        let room = max.saturating_sub(progress.count);
        let fits = chunk.len() <= room;
        chunk.truncate(room);
        if !chunk.is_empty() {
            progress.count += chunk.len();
            progress.chunks.push(Arc::new(chunk));
        }
        fits
    }

    /// Record how the walk ended. The list is complete only if it did not stop
    /// at the limit; both are recorded in one step, so a reader never sees one
    /// without the other.
    fn finish(&self, took: Duration, truncated: bool) {
        self.lock().ended = Some(Ended { took, truncated });
    }
}

/// What the index holds: the build queries read, and a refresh in progress.
/// The first build is visible from the start (a partial list while it walks);
/// a refresh replaces it only when it is complete.
struct State {
    visible: Arc<Build>,
    /// When the visible build finished (`None` while the first is walking).
    done_at: Option<Instant>,
    refresh: Option<Arc<Build>>,
}

struct Shared {
    state: Mutex<State>,
    shutdown: AtomicBool,
}

/// What a query sees of a root.
pub struct View {
    pub chunks: Vec<Arc<Vec<Entry>>>,
    /// The list is a whole, untruncated walk.
    pub complete: bool,
}

pub struct RootIndex {
    pub root: PathBuf,
    ignores: Arc<Gitignore>,
    limits: Limits,
    shared: Arc<Shared>,
    walks_started: Arc<AtomicUsize>,
}

impl RootIndex {
    /// Create the index and start its first walk.
    pub fn start(
        root: PathBuf,
        ignores: Gitignore,
        limits: Limits,
        walks_started: Arc<AtomicUsize>,
    ) -> Self {
        let index = RootIndex {
            root,
            ignores: Arc::new(ignores),
            limits,
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    visible: Arc::new(Build::default()),
                    done_at: None,
                    refresh: None,
                }),
                shutdown: AtomicBool::new(false),
            }),
            walks_started,
        };
        let first = Arc::clone(&index.lock().visible);
        index.begin_walk(first);
        index
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn begin_walk(&self, build: Arc<Build>) {
        self.walks_started.fetch_add(1, Ordering::SeqCst);
        let job = WalkJob {
            root: self.root.clone(),
            ignores: Arc::clone(&self.ignores),
            limits: self.limits.clone(),
            shared: Arc::clone(&self.shared),
            build,
        };
        std::thread::spawn(move || job.run());
    }

    /// The list to filter right now. Starts a refresh if the current list is
    /// old and none is already running.
    pub fn view(&self) -> View {
        let mut state = self.lock();
        let stale = state
            .done_at
            .is_some_and(|done| done.elapsed() >= self.limits.refresh_after);
        if stale && state.refresh.is_none() {
            let build = Arc::new(Build::default());
            state.refresh = Some(Arc::clone(&build));
            self.begin_walk(build);
        }
        let progress = state.visible.lock();
        View {
            chunks: progress.chunks.clone(),
            complete: progress.ended.as_ref().is_some_and(|e| !e.truncated),
        }
    }

    /// Whether the walk found `rel` (a path relative to the root): `Some` once
    /// a whole walk is done, `None` while it is not (so nothing is known). A
    /// path the walk skipped (ignored, hidden by a rule, not UTF-8) is not
    /// there. Backed by a set of hashes made once per walk; a collision could
    /// only report a path that is not there, and callers check it exists.
    pub fn has(&self, rel: &str) -> Option<bool> {
        let build = {
            let state = self.lock();
            state.done_at?;
            Arc::clone(&state.visible)
        };
        if build.lock().ended.as_ref().is_none_or(|e| e.truncated) {
            return None;
        }
        let paths = build.paths.get_or_init(|| {
            let progress = build.lock();
            progress
                .chunks
                .iter()
                .flat_map(|c| c.iter())
                .map(|e| hash_of(&e.rel))
                .collect()
        });
        Some(paths.contains(&hash_of(rel)))
    }

    /// For `doctor`: what the walk is doing.
    pub fn describe(&self) -> Described {
        let state = self.lock();
        let progress = state.visible.lock();
        match (&progress.ended, state.done_at) {
            (Some(ended), Some(done)) => Described::Ready {
                entries: progress.count,
                took: ended.took,
                age: done.elapsed(),
                truncated: ended.truncated,
                refreshing: state.refresh.is_some(),
                unreadable: state.visible.unreadable.load(Ordering::SeqCst),
            },
            _ => Described::Walking {
                entries: progress.count,
            },
        }
    }

    pub fn is_ready(&self) -> bool {
        self.lock().done_at.is_some()
    }
}

fn hash_of(rel: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    rel.hash(&mut hasher);
    hasher.finish()
}

pub enum Described {
    Walking {
        entries: usize,
    },
    Ready {
        entries: usize,
        took: Duration,
        age: Duration,
        truncated: bool,
        refreshing: bool,
        unreadable: usize,
    },
}

impl Drop for RootIndex {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
    }
}

struct WalkJob {
    root: PathBuf,
    ignores: Arc<Gitignore>,
    limits: Limits,
    shared: Arc<Shared>,
    build: Arc<Build>,
}

impl WalkJob {
    fn run(self) {
        let started = Instant::now();
        let mut batch: Vec<Entry> = Vec::with_capacity(self.limits.chunk_size);
        let mut truncated = false;
        'phases: for phase in [Phase::Shallow, Phase::Deep] {
            for entry in self.walker(phase).build() {
                if self.shared.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        // Skipped, but not silently: doctor says how many. The
                        // second pass meets the shallow levels again, so an
                        // error up there was already counted by the first.
                        let seen_before = matches!(phase, Phase::Deep)
                            && error.depth().is_some_and(|d| d <= SHALLOW_DEPTH);
                        if !seen_before {
                            self.build.unreadable.fetch_add(1, Ordering::SeqCst);
                        }
                        continue;
                    }
                };
                // The second pass sees the shallow levels again; they were
                // already added by the first.
                let skip_to = match phase {
                    Phase::Shallow => 0,
                    Phase::Deep => SHALLOW_DEPTH,
                };
                if entry.depth() <= skip_to {
                    continue;
                }
                let Some(found) = entry_for(&self.root, &entry) else {
                    continue;
                };
                batch.push(found);
                if batch.len() >= self.limits.chunk_size && !self.flush(&mut batch) {
                    truncated = true;
                    break 'phases;
                }
            }
        }
        truncated |= !self.flush(&mut batch);
        self.build.finish(started.elapsed(), truncated);
        // Promote: this walk is now the one queries use.
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.visible = Arc::clone(&self.build);
        state.done_at = Some(Instant::now());
        state.refresh = None;
    }

    /// Publish what has been found. `false`: the entry limit cut it short.
    fn flush(&self, batch: &mut Vec<Entry>) -> bool {
        if batch.is_empty() {
            return true;
        }
        let fits = self
            .build
            .publish(std::mem::take(batch), self.limits.max_entries);
        if !self.limits.chunk_pause.is_zero() {
            std::thread::sleep(self.limits.chunk_pause);
        }
        fits
    }

    fn walker(&self, phase: Phase) -> WalkBuilder {
        let ignores = Arc::clone(&self.ignores);
        let mut walker = WalkBuilder::new(&self.root);
        walker
            // Dotfiles are wanted (hyprland.conf lives in ~/.config); the
            // default ignore list removes the noisy hidden places instead.
            .hidden(false)
            // Honour .gitignore even where there is no .git directory.
            .require_git(false)
            .follow_links(false)
            .filter_entry(move |e| {
                if e.depth() == 0 {
                    return true;
                }
                let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                !ignores.matched(e.path(), is_dir).is_ignore()
            });
        // (Not `min_depth`: combined with `filter_entry` it panics inside the
        // `ignore` crate, so the second pass walks from the top and skips.)
        if let Phase::Shallow = phase {
            walker.max_depth(Some(SHALLOW_DEPTH));
        }
        walker
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Shallow,
    Deep,
}

/// A walk entry as an index entry, or `None` for things we skip: names that
/// aren't valid UTF-8, broken symlinks, sockets, pipes and devices.
fn entry_for(root: &Path, entry: &ignore::DirEntry) -> Option<Entry> {
    let rel = entry.path().strip_prefix(root).ok()?.to_str()?;
    let kind = entry.file_type()?;
    let is_dir = if kind.is_dir() {
        true
    } else if kind.is_file() {
        false
    } else if kind.is_symlink() {
        let target = std::fs::metadata(entry.path()).ok()?;
        if target.is_dir() {
            true
        } else if target.is_file() {
            false
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(Entry {
        rel: rel.into(),
        is_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(n: usize) -> Vec<Entry> {
        (0..n)
            .map(|i| Entry {
                rel: format!("e{i}").into(),
                is_dir: false,
            })
            .collect()
    }

    fn held(build: &Build) -> (usize, usize) {
        let progress = build.lock();
        (
            progress.count,
            progress.chunks.iter().map(|c| c.len()).sum(),
        )
    }

    #[test]
    fn a_chunk_that_does_not_fit_is_cut_at_the_limit_and_says_so() {
        // Seven entries, limit five, chunk four: the second chunk is cut.
        let build = Build::default();
        assert!(build.publish(entries(4), 5));
        assert!(!build.publish(entries(3), 5));
        assert_eq!(held(&build), (5, 5));
        // A chunk that lands exactly on the limit lost nothing.
        let build = Build::default();
        assert!(build.publish(entries(4), 5));
        assert!(build.publish(entries(1), 5));
        assert_eq!(held(&build), (5, 5));
        // Once full, anything more is dropped and reported.
        assert!(!build.publish(entries(1), 5));
        assert_eq!(held(&build), (5, 5));
    }

    #[test]
    fn publishers_at_once_never_pass_the_limit() {
        let build = Arc::new(Build::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (build, dropped) = (Arc::clone(&build), Arc::clone(&dropped));
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        if !build.publish(entries(3), 500) {
                            dropped.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // 2,400 offered, room for 500: exactly 500 held, in whole entries, and
        // the chunk that straddled the limit was the only partial one.
        assert_eq!(held(&build), (500, 500));
        assert!(dropped.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn the_end_of_a_walk_and_whether_it_was_cut_are_recorded_together() {
        let build = Build::default();
        assert!(build.lock().ended.is_none());
        build.finish(Duration::from_millis(5), true);
        let progress = build.lock();
        let ended = progress.ended.as_ref().unwrap();
        assert!(ended.truncated);
        assert_eq!(ended.took, Duration::from_millis(5));
    }

    #[test]
    fn a_walk_stops_when_its_index_is_dropped_and_leaves_a_consistent_build() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..400 {
            std::fs::write(dir.path().join(format!("f{n:03}")), "").unwrap();
        }
        let limits = Limits {
            chunk_size: 10,
            chunk_pause: Duration::from_millis(10),
            ..Limits::default()
        };
        let (ignores, _) = crate::rules::build(dir.path(), &[]);
        let index = RootIndex::start(
            dir.path().to_path_buf(),
            ignores,
            limits,
            Arc::new(AtomicUsize::new(0)),
        );
        while index.view().chunks.len() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let build = Arc::clone(&index.lock().visible);
        drop(index);
        std::thread::sleep(Duration::from_millis(150));
        let (count, total) = held(&build);
        assert_eq!(count, total, "what was published is whole");
        assert!(count < 400, "stopped early, at {count}");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(held(&build).0, count, "and published nothing more");
        assert!(
            build.lock().ended.is_none(),
            "it never claims to have finished"
        );
    }
}
