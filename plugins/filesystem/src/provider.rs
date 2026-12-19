//! The files provider: folder listings, and search over the shared walk.

use crate::listing;
use crate::rules;
use crate::walk::{Described, Limits, RootIndex};
use manifold_core::protocol::{Check, CheckState};
use manifold_core::{Cancel, Candidate, Class, Item, Provider, Query, Rank, Scorer, Sink};
use manifold_domains::files;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// What a user can set (Lua feeds these in milestone 4).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// `~`, used to shorten paths for display.
    pub home: Option<PathBuf>,
    /// Folders to search. Normally just the home folder.
    pub roots: Vec<PathBuf>,
    /// Extra ignore patterns (gitignore syntax) on top of the default list.
    pub extra_ignore: Vec<String>,
    pub limits: Limits,
}

impl Settings {
    /// The defaults: search the home folder.
    pub fn new(home: Option<PathBuf>) -> Self {
        Settings {
            roots: home.iter().cloned().collect(),
            home,
            extra_ignore: Vec::new(),
            limits: Limits::default(),
        }
    }
}

/// A search hit: (class, closeness, root, chunk, index in chunk).
type Hit = (Class, std::cmp::Reverse<i32>, u16, u32, u32);

pub struct Filesystem {
    home: Option<PathBuf>,
    roots: Vec<RootIndex>,
    limits: Limits,
    bad_patterns: Vec<String>,
    walks_started: Arc<AtomicUsize>,
    /// Some root lies inside another: the same file can be a hit from both, so
    /// search deduplicates by path (and costs nothing when no root overlaps).
    overlapping: bool,
}

impl Filesystem {
    /// Create the provider. This starts the first walk of each root in the
    /// background.
    pub fn new(settings: Settings) -> Self {
        let walks_started = Arc::new(AtomicUsize::new(0));
        let mut bad_patterns = Vec::new();
        // A root named twice is one root.
        let mut distinct: Vec<&PathBuf> = Vec::new();
        for root in &settings.roots {
            if root.is_dir() && !distinct.contains(&root) {
                distinct.push(root);
            }
        }
        let overlapping = distinct
            .iter()
            .any(|a| distinct.iter().any(|b| a != b && a.starts_with(b)));
        let roots = distinct
            .into_iter()
            .map(|root| {
                let (ignores, bad) = rules::build(root, &settings.extra_ignore);
                bad_patterns = bad;
                RootIndex::start(
                    root.clone(),
                    ignores,
                    settings.limits.clone(),
                    Arc::clone(&walks_started),
                )
            })
            .collect();
        Filesystem {
            home: settings.home,
            roots,
            limits: settings.limits,
            bad_patterns,
            walks_started,
            overlapping,
        }
    }

    /// How many walks have been started (the first, plus each refresh).
    pub fn walks_started(&self) -> usize {
        self.walks_started.load(Ordering::SeqCst)
    }

    /// Wait until every root has a finished walk. For tests and tooling.
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.roots.iter().all(RootIndex::is_ready) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Offer what is inside `dir`; say so if it cannot be read, and that the
    /// list is partial if some entry could not.
    fn list(&self, dir: &Path, text: &str, cancel: &Cancel, sink: &mut Sink) {
        match listing::children(dir, text, self.home.as_deref(), cancel) {
            Ok(found) => {
                sink.offer(found.candidates);
                if found.unreadable > 0 {
                    sink.mark_partial();
                }
            }
            Err(message) => sink.fail(message),
        }
    }

    fn search(&self, query: &Query, cancel: &Cancel, sink: &mut Sink) {
        let mut scorer = Scorer::new(&query.text);
        let deadline = Instant::now() + self.limits.query_budget;
        let mut partial = false;
        // (class, closeness, root, chunk, index): small, so a broad query
        // stays cheap. The core rates what is kept again, adding use.
        let mut hits: Vec<Hit> = Vec::new();
        let views: Vec<_> = self.roots.iter().map(RootIndex::view).collect();

        'scan: for (r, view) in views.iter().enumerate() {
            partial |= !view.complete;
            for (c, chunk) in view.chunks.iter().enumerate() {
                if cancel.is_cancelled() {
                    return;
                }
                if Instant::now() >= deadline {
                    partial = true;
                    break 'scan;
                }
                for (i, entry) in chunk.iter().enumerate() {
                    // Most entries match nothing: skip them before the scorer
                    // copies their paths (exact: see `could_match_path`).
                    if !scorer.could_match_path(&entry.rel) {
                        continue;
                    }
                    let name = name_of(&entry.rel);
                    if let Some(rating) = scorer.rate(name, [], Some(&entry.rel)) {
                        let rank = Rank::new(0, rating, depth_of(&entry.rel), 0, 0);
                        hits.push((
                            rating.class,
                            std::cmp::Reverse(rank.score),
                            r as u16,
                            c as u32,
                            i as u32,
                        ));
                    }
                }
            }
        }
        let path_of = |&(_, _, r, c, i): &Hit| {
            self.roots[r as usize]
                .root
                .join(&*views[r as usize].chunks[c as usize][i as usize].rel)
        };
        // The same file under two roots is one result: keep the better match.
        if self.overlapping {
            let mut best: std::collections::HashMap<PathBuf, Hit> =
                std::collections::HashMap::new();
            for hit in hits.drain(..) {
                let path = path_of(&hit);
                match best.get(&path) {
                    Some(have) if (have.0, have.1) <= (hit.0, hit.1) => {}
                    _ => {
                        best.insert(path, hit);
                    }
                }
            }
            hits.extend(best.into_values());
        }
        // Best class first, then closest, then shorter paths, then the path
        // itself: a total order, so which hits survive the cut never depends
        // on the order the walk found them in.
        let len =
            |&(_, _, r, c, i): &Hit| views[r as usize].chunks[c as usize][i as usize].rel.len();
        let order = |a: &Hit, b: &Hit| {
            (a.0, a.1, len(a))
                .cmp(&(b.0, b.1, len(b)))
                .then_with(|| path_of(a).cmp(&path_of(b)))
        };
        let keep = self.limits.max_results.min(hits.len());
        if keep < hits.len() {
            // More matched than are returned: say so, whatever the order.
            partial = true;
            hits.select_nth_unstable_by(keep, order);
            hits.truncate(keep);
        }
        hits.sort_by(order);

        let offered: Vec<Candidate> = hits
            .into_iter()
            .filter_map(|(_, _, r, c, i)| {
                let entry = &views[r as usize].chunks[c as usize][i as usize];
                let path = self.roots[r as usize].root.join(&*entry.rel);
                let item = listing::item_for(&path, entry.is_dir, self.home.as_deref())?;
                Some(
                    Candidate::new(item)
                        .name(name_of(&entry.rel))
                        .context(&*entry.rel)
                        .depth(depth_of(&entry.rel)),
                )
            })
            .collect();
        sink.offer(offered);
        if partial {
            sink.mark_partial();
        }
    }
}

/// The last segment of a path relative to its root: the name people use.
fn name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// How many levels a relative path has (`a.txt` is 1, `a/b.txt` is 2).
fn depth_of(rel: &str) -> u32 {
    rel.split('/').count() as u32
}

impl Provider for Filesystem {
    fn name(&self) -> &str {
        "filesystem"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == files::DOMAIN
    }

    fn query(&self, query: &Query, cancel: &Cancel, sink: &mut Sink) {
        if let Some(scope) = &query.scope {
            let dir = Path::new(scope);
            if dir.is_absolute() {
                self.list(dir, &query.text, cancel, sink);
            }
        } else if query.text.trim().is_empty() {
            for index in &self.roots {
                self.list(&index.root, "", cancel, sink);
            }
        } else {
            self.search(query, cancel, sink);
        }
    }

    fn describe(&self, id: &str) -> Option<Candidate> {
        let path = Path::new(id);
        if !path.is_absolute() {
            return None;
        }
        // Only what a search of a finished walk would offer: under a root, not
        // skipped by its rules; then it must still be there.
        let (rel, _) = self.roots.iter().find_map(|index| {
            let rel = path.strip_prefix(&index.root).ok()?.to_str()?;
            (!rel.is_empty() && index.has(rel) == Some(true)).then_some((rel, ()))
        })?;
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_dir() && !meta.is_file() {
            return None;
        }
        let item = listing::item_for(path, meta.is_dir(), self.home.as_deref())?;
        Some(
            Candidate::new(item)
                .name(name_of(rel))
                .context(rel)
                .depth(depth_of(rel)),
        )
    }

    fn scopes(&self) -> Vec<Item> {
        self.roots
            .iter()
            .filter_map(|index| self.resolve(&index.root.to_string_lossy()))
            .collect()
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        let path = Path::new(id);
        if !path.is_absolute() {
            return None;
        }
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_dir() && !meta.is_file() {
            return None;
        }
        listing::item_for(path, meta.is_dir(), self.home.as_deref())
    }

    fn parent(&self, id: &str) -> Option<String> {
        let path = Path::new(id);
        if !path.is_absolute() {
            return None;
        }
        path.parent()?.to_str().map(String::from)
    }

    fn diagnose(&self) -> Vec<Check> {
        let mut checks = Vec::new();
        if self.roots.is_empty() {
            checks.push(Check::missing(
                "file search",
                "no folder to search (no home folder, or the configured roots don't exist)",
                "no files to find",
            ));
        }
        for index in &self.roots {
            let shown = listing::display(&index.root, self.home.as_deref());
            checks.push(match index.describe() {
                Described::Walking { entries } => Check {
                    name: "file index".into(),
                    state: CheckState::Degraded,
                    detail: format!("{shown}: walking, {entries} found so far"),
                    cost: Some("searches answer from what is found so far and say so".into()),
                },
                Described::Ready {
                    entries,
                    took,
                    age,
                    truncated,
                    refreshing,
                    unreadable,
                } => {
                    let mut detail = format!(
                        "{shown}: {entries} entries, walked in {:.1}s, {}s ago{}",
                        took.as_secs_f32(),
                        age.as_secs(),
                        if refreshing { ", refreshing" } else { "" }
                    );
                    if unreadable > 0 {
                        detail.push_str(&format!(", {unreadable} folder(s) could not be read"));
                    }
                    if truncated {
                        detail.push_str(&format!(
                            ", stopped at the {}-entry limit",
                            self.limits.max_entries
                        ));
                    }
                    if truncated || unreadable > 0 {
                        Check {
                            name: "file index".into(),
                            state: CheckState::Degraded,
                            detail,
                            cost: Some("some files will not be found by search".into()),
                        }
                    } else {
                        Check::ok("file index", detail)
                    }
                }
            });
        }
        if !self.bad_patterns.is_empty() {
            checks.push(Check {
                name: "file ignore".into(),
                state: CheckState::Degraded,
                detail: format!("ignored invalid patterns: {}", self.bad_patterns.join(", ")),
                cost: Some("those patterns do not hide anything".into()),
            });
        }
        checks
    }
}
