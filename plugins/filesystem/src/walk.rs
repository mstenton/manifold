//! The shared in-memory walk of one root.
//!
//! A few background threads walk the root with the `ignore` crate (its parallel
//! walker) and append what they find, in chunks, to an in-memory list. Every query, from every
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
//!   partial list holds the places people look first. The second pass starts
//!   from the folders met at depth 4, so no folder is read twice, and it does
//!   not run when there are none.
//! - Workers are shared out over the roots (see [`Limits::walk_workers`]);
//!   chunks arrive in whatever order they fill, which nothing depends on: a
//!   search orders by a total order that ends in the path.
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
    /// Walker threads across all roots. Each root gets `max(1, this / roots)`
    /// (so five or more roots use one each, more than this in all).
    pub walk_workers: usize,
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
            walk_workers: 4,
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
        let truncated = AtomicBool::new(false);
        // Folders met at depth 4: where the second pass starts.
        let below = Mutex::new(Vec::new());
        self.walk(
            Phase::Shallow,
            std::slice::from_ref(&self.root),
            &below,
            &truncated,
        );
        let roots = std::mem::take(&mut *below.lock().unwrap_or_else(|e| e.into_inner()));
        if !roots.is_empty()
            && !truncated.load(Ordering::SeqCst)
            && !self.shared.shutdown.load(Ordering::Relaxed)
        {
            self.walk(Phase::Deep, &roots, &below, &truncated);
        }
        if self.shared.shutdown.load(Ordering::Relaxed) {
            return;
        }
        self.build
            .finish(started.elapsed(), truncated.load(Ordering::SeqCst));
        // Promote: this walk is now the one queries use.
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.visible = Arc::clone(&self.build);
        state.done_at = Some(Instant::now());
        state.refresh = None;
    }

    /// One pass over `roots` with the root's share of workers. Returns when
    /// every worker is done (they stop early at the limit or on shutdown).
    fn walk(
        &self,
        phase: Phase,
        roots: &[PathBuf],
        below: &Mutex<Vec<PathBuf>>,
        truncated: &AtomicBool,
    ) {
        self.walker(phase, roots)
            .threads(self.limits.walk_workers.max(1))
            .build_parallel()
            .run(|| {
                let mut worker = Worker {
                    job: self,
                    phase,
                    batch: Vec::with_capacity(self.limits.chunk_size),
                    below,
                    truncated,
                };
                Box::new(move |entry| worker.visit(entry))
            });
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

    fn walker(&self, phase: Phase, roots: &[PathBuf]) -> WalkBuilder {
        let ignores = Arc::clone(&self.ignores);
        let mut walker = WalkBuilder::new(&roots[0]);
        for root in &roots[1..] {
            walker.add(root);
        }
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
        // `ignore` crate, so the second pass starts from the folders below.)
        if let Phase::Shallow = phase {
            walker.max_depth(Some(SHALLOW_DEPTH));
        }
        walker
    }
}

/// One walker thread's state: the chunk it is filling.
struct Worker<'a> {
    job: &'a WalkJob,
    phase: Phase,
    batch: Vec<Entry>,
    below: &'a Mutex<Vec<PathBuf>>,
    truncated: &'a AtomicBool,
}

impl Worker<'_> {
    fn visit(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) -> ignore::WalkState {
        use ignore::WalkState::{Continue, Quit};
        if self.job.shared.shutdown.load(Ordering::Relaxed) {
            return Quit;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                // Skipped, but not silently: doctor says how many.
                self.job.build.unreadable.fetch_add(1, Ordering::SeqCst);
                return Continue;
            }
        };
        // Each pass starts at a folder already published: skip the start itself.
        if entry.depth() == 0 {
            return Continue;
        }
        let Some(found) = entry_for(&self.job.root, &entry) else {
            return Continue;
        };
        // A real folder at the depth where the first pass stops: the second
        // pass walks below it.
        if matches!(self.phase, Phase::Shallow)
            && entry.depth() == SHALLOW_DEPTH
            && entry.file_type().is_some_and(|t| t.is_dir())
        {
            self.below
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(entry.path().to_path_buf());
        }
        self.batch.push(found);
        if self.batch.len() >= self.job.limits.chunk_size && !self.job.flush(&mut self.batch) {
            self.truncated.store(true, Ordering::SeqCst);
            return Quit;
        }
        Continue
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        // The worker's last, short chunk (not after a shutdown: nobody reads it).
        if !self.job.shared.shutdown.load(Ordering::Relaxed) && !self.job.flush(&mut self.batch) {
            self.truncated.store(true, Ordering::SeqCst);
        }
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

    // ---- Visibility: the parallel walk indexes what the 0.3.3 walk did. ----

    use std::collections::BTreeSet;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    /// The 0.3.3 walk, as it was: one thread, shallow pass, then a second
    /// pass from the root that skips what the first had. Returns the paths
    /// (relative, `/`-separated) and the number of unreadable folders counted.
    fn serial_oracle(root: &Path, ignores: &Arc<Gitignore>) -> (BTreeSet<String>, usize) {
        let mut found = BTreeSet::new();
        let mut unreadable = 0;
        for phase in [Phase::Shallow, Phase::Deep] {
            let ignores = Arc::clone(ignores);
            let mut walker = WalkBuilder::new(root);
            walker
                .hidden(false)
                .require_git(false)
                .follow_links(false)
                .filter_entry(move |e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                    !ignores.matched(e.path(), is_dir).is_ignore()
                });
            if let Phase::Shallow = phase {
                walker.max_depth(Some(SHALLOW_DEPTH));
            }
            for entry in walker.build() {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        let seen_before = matches!(phase, Phase::Deep)
                            && error.depth().is_some_and(|d| d <= SHALLOW_DEPTH);
                        if !seen_before {
                            unreadable += 1;
                        }
                        continue;
                    }
                };
                let skip_to = match phase {
                    Phase::Shallow => 0,
                    Phase::Deep => SHALLOW_DEPTH,
                };
                if entry.depth() <= skip_to {
                    continue;
                }
                if let Some(e) = entry_for(root, &entry) {
                    found.insert(format!("{}{}", e.rel, if e.is_dir { "/" } else { "" }));
                }
            }
        }
        (found, unreadable)
    }

    /// What an index of `root` holds once its walk is done.
    fn indexed(
        root: &Path,
        extra: &[String],
        workers: usize,
        chunk: usize,
    ) -> (BTreeSet<String>, usize) {
        let (ignores, _) = crate::rules::build(root, extra);
        let limits = Limits {
            walk_workers: workers,
            chunk_size: chunk,
            ..Limits::default()
        };
        let index = RootIndex::start(
            root.to_path_buf(),
            ignores,
            limits,
            Arc::new(AtomicUsize::new(0)),
        );
        let deadline = Instant::now() + Duration::from_secs(120);
        while !index.is_ready() {
            assert!(Instant::now() < deadline, "walk never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        let view = index.view();
        assert!(view.complete);
        let all: Vec<String> = view
            .chunks
            .iter()
            .flat_map(|c| c.iter())
            .map(|e| format!("{}{}", e.rel, if e.is_dir { "/" } else { "" }))
            .collect();
        let set: BTreeSet<String> = all.iter().cloned().collect();
        assert_eq!(all.len(), set.len(), "an entry was indexed twice");
        let unreadable = index.lock().visible.unreadable.load(Ordering::SeqCst);
        (set, unreadable)
    }

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    /// Put permissions back so the temporary folder can be removed.
    struct Unlock(Vec<PathBuf>);
    impl Drop for Unlock {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::set_permissions(
                    p,
                    std::os::unix::fs::PermissionsExt::from_mode(0o755),
                );
            }
        }
    }

    /// Everything that can change what a walk shows, at every depth around the
    /// point where the first pass stops (4).
    fn awkward_tree(root: &Path) -> Unlock {
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        for rel in [
            "top.txt",
            "d1/d2/d3/file3.txt",
            "d1/d2/d3/d4/file4.txt",
            "d1/d2/d3/d4/d5/d6/d7/deep.txt",
            "d1/d2/d3/d4/d5/.hidden",
            "d1/d2/d3/d4/empty/.keep",
            ".hidden/x",
            ".git/config",
            "node_modules/m.js",
            "a/target/t",
            "a/b/c/d/target/t",
            "a/b/c/d/e/node_modules/z",
            "a/b/c/d/e/f/keep.txt",
            "ig1/a.log",
            "ig1/keep.log",
            "ig1/build/out",
            "ig1/sub/build/out",
            "ig1/anchored",
            "ig1/sub/anchored",
            "ig1/ig2/ig3/d4/d5x/x.txt",
            "ig1/ig2/ig3/d4/d5y/y.txt",
            "ig1/ig2/skip.tmp",
            "ig1/ig2/keep.dat",
            "p/x.log",
            "p/q/r/s/t/u/z.log",
            "p/q/r/s/t/u/y.log",
            "p/q/r/s/t/k.txt",
            "n1/n2/n3/n4/n5/n6/n7/n8/bottom.txt",
        ] {
            touch(root, rel);
        }
        write("ig1/.gitignore", "*.log\n!keep.log\nbuild/\n/anchored\n");
        write("ig1/ig2/ig3/.gitignore", "d5x/\n");
        write("ig1/ig2/.ignore", "*.tmp\n");
        write("p/.gitignore", "*.log\n");
        write("p/q/r/s/t/u/.gitignore", "!z.log\n");
        // Links and special files, at the depth where the first pass stops.
        let link = |target: &str, name: &str| {
            let _ = std::fs::create_dir_all(root.join(name).parent().unwrap());
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link("top.txt", "link-file");
        link("d1", "link-dir");
        link("nowhere", "link-broken");
        link("../..", "d1/d2/d3/link-dir4");
        link("../../d4/file4.txt", "d1/d2/d3/link-file4");
        std::fs::create_dir_all(root.join("d1/d2/d3")).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("d1/d2/d3/pipe4"))
                .status()
                .unwrap()
                .success()
        );
        let _socket =
            std::os::unix::net::UnixListener::bind(root.join("d1/d2/d3/d4/sock5")).unwrap();
        // Names that are not UTF-8, at two depths.
        for name in ["d1/bad-\u{1}", "d1/d2/d3/d4/d5/d6/bad-"] {
            let mut raw = root.join(name).into_os_string().into_vec();
            raw.push(0xff);
            std::fs::write(std::ffi::OsStr::from_bytes(&raw), "").unwrap();
        }
        // Folders that cannot be read: one level in, exactly at the depth
        // where the first pass stops, and below it.
        let mut locked = Vec::new();
        for dir in ["lock1", "d1/d2/d3/lock4", "d1/d2/d3/d4/lock5"] {
            touch(root, &format!("{dir}/x"));
            let path = root.join(dir);
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o000))
                .unwrap();
            locked.push(path);
        }
        Unlock(locked)
    }

    #[test]
    fn every_worker_count_indexes_what_the_0_3_3_walk_did() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let _unlock = awkward_tree(&root);
        let extra = vec!["*.bin".to_string()];
        touch(&root, "d1/d2/d3/d4/x.bin");
        let (ignores, _) = crate::rules::build(&root, &extra);
        let (want, old_unreadable) = serial_oracle(&root, &Arc::new(ignores));
        assert!(want.len() > 40, "the fixture found {} entries", want.len());
        for must in [
            "d1/d2/d3/d4/d5/d6/d7/deep.txt",
            "ig1/keep.log",
            "p/q/r/s/t/u/z.log",
        ] {
            assert!(want.contains(must), "oracle lacks {must}");
        }
        for must_not in [
            "ig1/a.log",
            "d1/d2/d3/d4/x.bin",
            "p/x.log",
            "d1/d2/d3/pipe4",
        ] {
            assert!(!want.contains(must_not), "oracle has {must_not}");
        }
        for (workers, chunk) in [(1, 2048), (2, 3), (4, 2048), (4, 1), (8, 5), (16, 2048)] {
            let (got, unreadable) = indexed(&root, &extra, workers, chunk);
            assert_eq!(got, want, "{workers} workers, chunks of {chunk}");
            // The one deliberate difference: a folder that cannot be read,
            // exactly where the first pass stops, is counted now. 0.3.3 took
            // the error for one the first pass had already counted.
            assert_eq!(unreadable, old_unreadable + 1, "{workers} workers");
        }
    }

    #[test]
    fn a_tree_that_never_reaches_depth_four_needs_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for rel in ["a/b/c/file", "a/x", "y"] {
            touch(&root, rel);
        }
        let (ignores, _) = crate::rules::build(&root, &[]);
        let (want, _) = serial_oracle(&root, &Arc::new(ignores));
        for workers in [1, 4] {
            assert_eq!(indexed(&root, &[], workers, 2048).0, want);
        }
    }

    /// The two synthetic trees of `scripts/bench`, whole: run by hand with
    /// `BENCH_TREES=~/.cache/manifold-bench/trees cargo test -p
    /// manifold-plugin-filesystem --release -- --ignored whole_synthetic`.
    #[test]
    #[ignore = "needs the 488,000-entry trees of scripts/bench --keep"]
    fn whole_synthetic_trees_are_indexed_as_0_3_3_did() {
        let base = PathBuf::from(std::env::var("BENCH_TREES").expect("BENCH_TREES"));
        for kind in ["shallow", "deep"] {
            let root = base.join(kind);
            let (ignores, _) = crate::rules::build(&root, &[]);
            let (want, _) = serial_oracle(&root, &Arc::new(ignores));
            assert!(want.len() >= 488_000, "{kind}: {}", want.len());
            let (got, unreadable) = indexed(&root, &[], 4, 2048);
            assert_eq!(unreadable, 0);
            assert!(
                got == want,
                "{kind}: {} indexed, {} expected",
                got.len(),
                want.len()
            );
        }
    }
}
