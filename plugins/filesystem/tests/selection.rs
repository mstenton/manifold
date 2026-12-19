//! Which hits survive the cut of the file provider, against an exhaustive model
//! written here the way 0.3.3 did it: rate every entry, sort everything by
//! (class, score, path length, path), keep the first `max_results`. The bounded
//! selection that replaced it must keep exactly those, and flag a cut exactly
//! when more matched than were kept.

use manifold_core::engine::Engine;
use manifold_core::{Cancel, Order, Rank, Registry, Scorer};
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem::{Filesystem, Navigate, Settings};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Every file and folder of the fixture, relative to its root.
fn make(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    // The same names in many folders (ties on everything but the path), names
    // that differ only in `-` against `/` (component order is not byte order),
    // equal lengths, and a few exact and prefix matches.
    for d in [
        "a", "a-b", "a/b", "a.b", "ab", "a b", "b", "c-d/e", "c/d-e", "c/d/e",
    ] {
        for f in ["conf", "conf.txt", "xconf", "config", "c-onf", "cfg", "x"] {
            files.push(format!("{d}/{f}"));
        }
    }
    for n in 0..40 {
        files.push(format!("many/f{n:02}/conf"));
        files.push(format!("many/f{n:02}-conf"));
    }
    files.push("conf".into());
    files.push("deep/er/and/er/conf".into());
    for rel in &files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    let mut all: BTreeSet<String> = BTreeSet::new();
    for rel in &files {
        let mut at = String::new();
        for part in rel.split('/') {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(part);
            all.insert(at.clone());
        }
    }
    all.into_iter().collect()
}

type Key = (manifold_core::Class, std::cmp::Reverse<i32>, usize, PathBuf);

/// What one root offers for `text`: key and absolute path of every match.
fn hits(root: &Path, entries: &[String], text: &str) -> Vec<(Key, PathBuf)> {
    let mut scorer = Scorer::new(text);
    entries
        .iter()
        .filter_map(|rel| {
            let name = rel.rsplit('/').next().unwrap();
            let rating = scorer.rate(name, [], Some(rel))?;
            let depth = rel.split('/').count() as u32;
            let score = Rank::new(0, rating, depth, 0, 0).score;
            let path = root.join(rel);
            Some((
                (
                    rating.class,
                    std::cmp::Reverse(score),
                    rel.len(),
                    path.clone(),
                ),
                path,
            ))
        })
        .collect()
}

/// The 0.3.3 selection, exhaustively: (kept absolute paths, a cut happened).
fn model(roots: &[(PathBuf, Vec<String>)], text: &str, keep: usize) -> (BTreeSet<String>, bool) {
    // One file under two roots is one result: the better match wins, the
    // earlier root on a tie.
    let mut best: HashMap<PathBuf, Key> = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();
    for (root, entries) in roots {
        for (key, path) in hits(root, entries, text) {
            match best.get(&path) {
                Some(have) if (have.0, have.1) <= (key.0, key.1) => {}
                Some(_) => {
                    best.insert(path, key);
                }
                None => {
                    order.push(path.clone());
                    best.insert(path, key);
                }
            }
        }
    }
    let mut keys: Vec<Key> = order.iter().map(|p| best[p].clone()).collect();
    keys.sort();
    let cut = keys.len() > keep;
    keys.truncate(keep);
    (
        keys.into_iter()
            .map(|k| k.3.to_string_lossy().into_owned())
            .collect(),
        cut,
    )
}

fn provider_says(
    roots: &[PathBuf],
    root: &Path,
    text: &str,
    keep: usize,
) -> (BTreeSet<String>, bool) {
    let mut settings = Settings::new(Some(root.to_path_buf()));
    settings.roots = roots.to_vec();
    settings.limits.max_results = keep;
    settings.limits.chunk_size = 7;
    let fs = Arc::new(Filesystem::new(settings));
    assert!(fs.wait_ready(Duration::from_secs(20)));
    let engine = Engine::new(
        Registry::new()
            .provider(fs)
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Navigate)),
    );
    let last = std::sync::Mutex::new(Vec::new());
    let outcome = engine.query_ordered(
        text,
        Some("files"),
        None,
        Order::Stable,
        &Cancel::new(),
        &|s| *last.lock().unwrap() = s.items,
    );
    let ids = last
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    (ids, outcome.partial)
}

#[test]
fn the_bounded_selection_keeps_exactly_what_an_exhaustive_sort_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let entries = make(&root);
    let sub = |rel: &str| -> Vec<String> {
        let prefix = format!("{rel}/");
        entries
            .iter()
            .filter_map(|e| e.strip_prefix(&prefix).map(String::from))
            .collect()
    };
    let configs: Vec<(&str, Vec<PathBuf>)> = vec![
        ("one root", vec![root.clone()]),
        ("two disjoint roots", vec![root.join("a"), root.join("c")]),
        (
            "disjoint, other order",
            vec![root.join("c"), root.join("a"), root.join("many")],
        ),
        (
            "nested roots",
            vec![root.clone(), root.join("a"), root.join("c/d")],
        ),
        (
            "repeated and nested",
            vec![root.join("c"), root.clone(), root.clone(), root.join("c/d")],
        ),
    ];
    for (label, roots) in &configs {
        let mut distinct: Vec<PathBuf> = Vec::new();
        for r in roots {
            if !distinct.contains(r) {
                distinct.push(r.clone());
            }
        }
        let modelled: Vec<(PathBuf, Vec<String>)> = distinct
            .iter()
            .map(|r| {
                let rel = r.strip_prefix(&root).unwrap().to_str().unwrap().to_string();
                (
                    r.clone(),
                    if rel.is_empty() {
                        entries.clone()
                    } else {
                        sub(&rel)
                    },
                )
            })
            .collect();
        for text in ["conf", "c", "x", "a", "cfg", "onf", "zz", "d/e", "con"] {
            for keep in [1, 2, 3, 7, 25, 60, 200] {
                let want = model(&modelled, text, keep);
                let got = provider_says(roots, &root, text, keep);
                assert_eq!(got, want, "{label}: text {text:?}, keep {keep}");
            }
        }
    }
}
