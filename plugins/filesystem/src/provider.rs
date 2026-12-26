//! The files provider: folder listings, and search over the shared walk.

use crate::listing;
use crate::rules;
use crate::walk::{Described, Limits, RootIndex};
use manifold_core::protocol::{Check, CheckState};
use manifold_core::{
    Cancel, Candidate, Class, Item, Live, Provider, Query, Rank, Scorer, Sink, Sketch, Watching,
};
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
        // The walker threads are shared out over the roots.
        let mut per_root = settings.limits.clone();
        per_root.walk_workers = (settings.limits.walk_workers / distinct.len().max(1)).max(1);
        let roots = distinct
            .into_iter()
            .map(|root| {
                let (ignores, bad) = rules::build(root, &settings.extra_ignore);
                // Every root's, once each (the same pattern is bad for all).
                for pattern in bad {
                    if !bad_patterns.contains(&pattern) {
                        bad_patterns.push(pattern);
                    }
                }
                RootIndex::start(
                    root.clone(),
                    ignores,
                    per_root.clone(),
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
        match listing::children(dir, text, cancel) {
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
        let views: Vec<_> = self.roots.iter().map(RootIndex::view).collect();
        let rel_of = |&(_, _, r, c, i): &Hit| -> &str {
            &views[r as usize].chunks[c as usize][i as usize].rel
        };
        // Best class first, then closest, then shorter paths, then the path
        // itself: a total order, so which hits survive the cut never depends
        // on the order the walk found them in. Paths compare as `PathBuf`s do
        // (by component), without building them.
        let order = |a: &Hit, b: &Hit| {
            let (ra, rb) = (rel_of(a), rel_of(b));
            (a.0, a.1, ra.len())
                .cmp(&(b.0, b.1, rb.len()))
                .then_with(|| {
                    cmp_paths(
                        &self.roots[a.2 as usize].root,
                        ra,
                        &self.roots[b.2 as usize].root,
                        rb,
                    )
                })
        };
        let keep = self.limits.max_results;
        // (class, closeness, root, chunk, index): small, so a broad query
        // stays cheap. The core rates what is kept again, adding use.
        //
        // Roots that do not overlap keep only the best `keep` hits as they
        // arrive (a bounded heap, worst on top). When they overlap, one file
        // can be a hit under two roots and the better of the two must win
        // whichever the heap has already dropped, so every hit is collected
        // (as before) and the cut is made once they are merged.
        let mut best: std::collections::BinaryHeap<Kept<'_, _>> =
            std::collections::BinaryHeap::new();
        let mut hits: Vec<Hit> = Vec::new();
        let mut matched = 0usize;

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
                    // A relation's test, before anything is ranked or built.
                    if let Some(filter) = &query.filter
                        && !filter.allows(&Sketch {
                            name,
                            kind: if entry.is_dir {
                                files::TYPE_FOLDER
                            } else {
                                files::TYPE_FILE
                            },
                        })
                    {
                        continue;
                    }
                    if let Some(rating) = scorer.rate(name, [], Some(&entry.rel)) {
                        let rank = Rank::new(0, rating, depth_of(&entry.rel), 0, 0);
                        let hit: Hit = (
                            rating.class,
                            std::cmp::Reverse(rank.score),
                            r as u16,
                            c as u32,
                            i as u32,
                        );
                        matched += 1;
                        if self.overlapping {
                            hits.push(hit);
                        } else if best.len() < keep {
                            best.push(Kept(hit, &order));
                        } else if let Some(mut worst) = best.peek_mut() {
                            let hit = Kept(hit, &order);
                            if hit < *worst {
                                *worst = hit;
                            }
                        }
                    }
                }
            }
        }
        if self.overlapping {
            // The same file under two roots is one result: keep the better match.
            let path_of = |hit: &Hit| self.roots[hit.2 as usize].root.join(rel_of(hit));
            let mut best_of: std::collections::HashMap<PathBuf, Hit> =
                std::collections::HashMap::new();
            for hit in hits.drain(..) {
                let path = path_of(&hit);
                match best_of.get(&path) {
                    Some(have) if (have.0, have.1) <= (hit.0, hit.1) => {}
                    _ => {
                        best_of.insert(path, hit);
                    }
                }
            }
            hits.extend(best_of.into_values());
            let keep = keep.min(hits.len());
            if keep < hits.len() {
                // More matched than are returned: say so, whatever the order.
                partial = true;
                hits.select_nth_unstable_by(keep, &order);
                hits.truncate(keep);
            }
            hits.sort_by(&order);
        } else {
            // More matched than are returned: say so, whatever the order.
            partial |= matched > keep;
            hits = best.into_sorted_vec().into_iter().map(|k| k.0).collect();
        }

        let offered: Vec<Candidate> = hits
            .into_iter()
            .filter_map(|(_, _, r, c, i)| {
                let entry = &views[r as usize].chunks[c as usize][i as usize];
                let path = self.roots[r as usize].root.join(&*entry.rel);
                let item = listing::item_for(&path, entry.is_dir)?;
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

/// A hit in the bounded heap, ordered by the search's total order.
struct Kept<'a, F>(Hit, &'a F);

impl<F: Fn(&Hit, &Hit) -> std::cmp::Ordering> PartialEq for Kept<'_, F> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl<F: Fn(&Hit, &Hit) -> std::cmp::Ordering> Eq for Kept<'_, F> {}
impl<F: Fn(&Hit, &Hit) -> std::cmp::Ordering> PartialOrd for Kept<'_, F> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<F: Fn(&Hit, &Hit) -> std::cmp::Ordering> Ord for Kept<'_, F> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.1)(&self.0, &other.0)
    }
}

/// How `root.join(a)` and `other.join(b)` compare as paths, without joining.
fn cmp_paths(root_a: &Path, a: &str, root_b: &Path, b: &str) -> std::cmp::Ordering {
    root_a
        .components()
        .chain(Path::new(a).components())
        .cmp(root_b.components().chain(Path::new(b).components()))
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
        if query.filter.is_some() {
            // Everything that passes, ranked: a search, with or without text.
            self.search(query, cancel, sink);
        } else if let Some(scope) = &query.scope {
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

    fn rescue(&self, id: &str) -> Option<Candidate> {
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
        let item = listing::item_for(path, meta.is_dir())?;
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
        listing::item_for(path, meta.is_dir())
    }

    /// What is on disk changes under us, and nothing tells us: a folder that
    /// is browsed, or a file that is watched, is read again at the watcher's
    /// pace (no faster than once a second). A search of the index is not
    /// re-asked: the index is built once.
    fn live(&self, what: Watching<'_>) -> Live {
        let on_disk = match what {
            Watching::Item(id) => Path::new(id).is_absolute(),
            // Following a relation from a file is not reading the disk.
            Watching::Query(q) => {
                q.relation.is_none()
                    && q.scope
                        .as_deref()
                        .is_some_and(|s| Path::new(s).is_absolute())
            }
        };
        if on_disk {
            Live::Sampled {
                every: std::time::Duration::from_secs(1),
            }
        } else {
            Live::Static
        }
    }

    fn relations(&self) -> Vec<manifold_core::RelationSpec> {
        vec![manifold_core::RelationSpec::new(
            manifold_domains::files::RELATION_FOLDER,
            "Folder",
            manifold_core::Answer::Stored,
        )]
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
            let shown = manifold_domains::files::display(&index.root, self.home.as_deref());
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The cut breaks ties by `PathBuf` order (by component, so `a/b` sorts
    /// before `a-b`); comparing without joining must agree with it exactly.
    #[test]
    fn comparing_paths_without_joining_is_comparing_the_joined_paths() {
        let parts = ["a", "a-b", "a.b", "A", "b", "é", "a b", "", "ab", "-"];
        let mut rels = Vec::new();
        for x in parts {
            for y in parts {
                for z in ["", "c", "c-d"] {
                    let rel = [x, y, z]
                        .iter()
                        .filter(|p| !p.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join("/");
                    if !rel.is_empty() {
                        rels.push(rel);
                    }
                }
            }
        }
        let roots = ["/", "/r", "/r/a", "/r-a", "/r/a-b"];
        for (ra, rb) in roots.iter().flat_map(|a| roots.iter().map(move |b| (a, b))) {
            for a in &rels {
                for b in rels.iter().step_by(7) {
                    let want = Path::new(ra).join(a).cmp(&Path::new(rb).join(b));
                    assert_eq!(
                        cmp_paths(Path::new(ra), a, Path::new(rb), b),
                        want,
                        "{ra}+{a} vs {rb}+{b}"
                    );
                }
            }
        }
    }
}
