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
#[derive(Default)]
struct Build {
    chunks: Mutex<Vec<Arc<Vec<Entry>>>>,
    count: AtomicUsize,
    finished: AtomicBool,
    /// Stopped at `max_entries`.
    truncated: AtomicBool,
    /// Entries the walk could not read (a folder it was not allowed into).
    unreadable: AtomicUsize,
    took: Mutex<Option<Duration>>,
    /// Hashes of every relative path, made on first use (see
    /// [`RootIndex::has`]); only for a finished, untruncated walk.
    paths: std::sync::OnceLock<std::collections::HashSet<u64>>,
}

struct State {
    current: Option<(Arc<Build>, Instant)>,
    building: Option<Arc<Build>>,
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
                    current: None,
                    building: None,
                }),
                shutdown: AtomicBool::new(false),
            }),
            walks_started,
        };
        let mut state = index.lock();
        index.begin_walk(&mut state);
        drop(state);
        index
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn begin_walk(&self, state: &mut State) {
        let build = Arc::new(Build::default());
        state.building = Some(Arc::clone(&build));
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
            .current
            .as_ref()
            .is_some_and(|(_, done)| done.elapsed() >= self.limits.refresh_after);
        if stale && state.building.is_none() {
            self.begin_walk(&mut state);
        }
        let build = match &state.current {
            Some((build, _)) => build,
            None => state
                .building
                .as_ref()
                .expect("a walk is always running or done"),
        };
        let complete =
            build.finished.load(Ordering::SeqCst) && !build.truncated.load(Ordering::SeqCst);
        View {
            chunks: build
                .chunks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            complete,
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
            let (build, _) = state.current.as_ref()?;
            Arc::clone(build)
        };
        if build.truncated.load(Ordering::SeqCst) {
            return None;
        }
        let paths = build.paths.get_or_init(|| {
            let chunks = build.chunks.lock().unwrap_or_else(|e| e.into_inner());
            chunks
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
        match (&state.current, &state.building) {
            (Some((build, done)), building) => Described::Ready {
                entries: build.count.load(Ordering::SeqCst),
                took: build
                    .took
                    .lock()
                    .map(|t| t.unwrap_or_default())
                    .unwrap_or_default(),
                age: done.elapsed(),
                truncated: build.truncated.load(Ordering::SeqCst),
                refreshing: building.is_some(),
                unreadable: build.unreadable.load(Ordering::SeqCst),
            },
            (None, Some(build)) => Described::Walking {
                entries: build.count.load(Ordering::SeqCst),
            },
            (None, None) => Described::Walking { entries: 0 },
        }
    }

    pub fn is_ready(&self) -> bool {
        self.lock().current.is_some()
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
                if batch.len() >= self.limits.chunk_size {
                    self.flush(&mut batch);
                    if self.build.count.load(Ordering::SeqCst) >= self.limits.max_entries {
                        self.build.truncated.store(true, Ordering::SeqCst);
                        break 'phases;
                    }
                }
            }
        }
        self.flush(&mut batch);
        *self.build.took.lock().unwrap_or_else(|e| e.into_inner()) = Some(started.elapsed());
        self.build.finished.store(true, Ordering::SeqCst);
        // Promote: this walk is now the one queries use.
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.current = Some((Arc::clone(&self.build), Instant::now()));
        state.building = None;
    }

    fn flush(&self, batch: &mut Vec<Entry>) {
        if batch.is_empty() {
            return;
        }
        let chunk = Arc::new(std::mem::take(batch));
        self.build.count.fetch_add(chunk.len(), Ordering::SeqCst);
        self.build
            .chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(chunk);
        if !self.limits.chunk_pause.is_zero() {
            std::thread::sleep(self.limits.chunk_pause);
        }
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
