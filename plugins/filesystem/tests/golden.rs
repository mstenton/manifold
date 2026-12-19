//! The 0.3.4 rule is "faster, never different". This test holds the complete
//! answers (ids, ranks, flags) of about a hundred queries over one fixture, as
//! captured from the v0.3.3 code (`golden/v0.3.3.txt`). Every speed change must
//! leave the file as it is.
//!
//! The usage clock is frozen, ranks are recorded as `Rank` (not `Ranked`), and
//! paths are relative to the fixture root, so the file is the same on any
//! machine. To rewrite it (only when a change is *meant* to differ, which 0.3.4
//! has none of): `GOLDEN_UPDATE=1 cargo test -p manifold-plugin-filesystem --test golden`.

use manifold_core::engine::Engine;
use manifold_core::{Cancel, Order, Registry, Usage};
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem::{Filesystem, Navigate, Settings};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FROZEN: u64 = 1_900_000_000;
const DAY: u64 = 86_400;

fn frozen() -> u64 {
    FROZEN
}

fn touch(root: &Path, rel: &str) {
    write(root, rel, "");
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Everything the queries below can find, chosen to make ties and edge cases:
/// the same names in many folders, capitals, Unicode, dotfiles, ignore files
/// at several depths (with a negation), links, special files, and a bulk of
/// files that overflows the cut of 200.
fn fixture(root: &Path) {
    for dir in ["a", "b", "c", "d/e", "d/f/g", "h/i/j/k/l"] {
        for name in ["conf.txt", "config", "config.toml", "cfg.md", "Config.org"] {
            touch(root, &format!("{dir}/{name}"));
        }
    }
    for rel in [
        "README.org",
        "ReadMe.md",
        "readme.txt",
        "docs/README",
        "Makefile",
        "src/main.rs",
        "src/lib.rs",
        "src/rank/main.rs",
        "Projects/manifold/src/main.rs",
        "Projects/manifold/README.org",
        "Projects/web/app.js",
        "Projects/web/target/debug/junk.bin",
        "Documents/report.txt",
        "Documents/notes/todo.md",
        ".bashrc",
        ".config/app/config.toml",
        ".config/hypr/hyprland.conf",
        ".cache/thing",
        "node_modules/pkg/index.js",
        "zeta.txt",
        "x/y/z/deep.txt",
        "Café/résumé.txt",
        "cafe/resume.txt",
        "日本語/ファイル.txt",
        "İstanbul/kitap.txt",
        "\u{212A}elvin/Kelvin.txt",
        "kelvin/KELVIN.txt",
        "tab\tname/with space.txt",
        "UPPER/LOWER.txt",
        "Ünï/çödé.rs",
    ] {
        touch(root, rel);
    }
    // 250 files that all match "item": more than the cut keeps.
    for n in 0..250 {
        touch(root, &format!("bulk/item{n:04}.txt"));
    }
    // Equal scores, equal lengths, different folders.
    for n in 0..30 {
        touch(root, &format!("tie{}/same.log", n % 10));
        touch(root, &format!("tie{}/other{n}/same.log", n % 5));
    }
    // Ignore files at several depths, with a negation and an anchored rule.
    write(
        root,
        "ig/.gitignore",
        "*.log\n!keep.log\n/top-only\nbuild/\n",
    );
    for rel in [
        "ig/a.log",
        "ig/keep.log",
        "ig/top-only",
        "ig/sub/top-only",
        "ig/build/out",
        "ig/sub/build/out",
        "ig/sub/z.log",
        "ig/sub/ok.txt",
    ] {
        touch(root, rel);
    }
    write(
        root,
        "ig/sub/deeper/.gitignore",
        "ok2.txt\n!z2.log\n*.log\n",
    );
    for rel in [
        "ig/sub/deeper/ok2.txt",
        "ig/sub/deeper/z2.log",
        "ig/sub/deeper/y.log",
        "ig/sub/deeper/fine.txt",
        "ig/l1/l2/l3/l4/l5/deep.log",
        "ig/l1/l2/l3/l4/l5/deep.txt",
    ] {
        touch(root, rel);
    }
    write(root, "ig/l1/l2/.gitignore", "l5/\n");
    // Links and special files.
    std::os::unix::fs::symlink(root.join("Documents"), root.join("link-to-docs")).unwrap();
    std::os::unix::fs::symlink(root.join("zeta.txt"), root.join("link-to-zeta")).unwrap();
    std::os::unix::fs::symlink(root.join("nowhere"), root.join("broken")).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(root.join("a/pipe"))
        .status()
        .unwrap();
    assert!(status.success());
    let _socket = std::os::unix::net::UnixListener::bind(root.join("a/sock")).unwrap();
}

const TEXTS: &[&str] = &[
    "",
    "c",
    "co",
    "con",
    "conf",
    "config",
    "cfg",
    "zzzz",
    "Conf",
    "CONF",
    "Config",
    "readme",
    "README",
    "ReadMe",
    "rd",
    "é",
    "cafe",
    "café",
    "résumé",
    "resume",
    "日本",
    "ファ",
    "kelvin",
    "Kelvin",
    "k",
    "K",
    "item",
    "item0",
    "item01",
    "bulk/item",
    "a/conf",
    "src main",
    "main rs",
    ".conf",
    ".config",
    "hypr",
    "txt",
    "md",
    "org",
    "t x",
    "/",
    "x/y/z",
    "same",
    "same.log",
    "tie1",
    "log",
    "keep",
    "top-only",
    "ok",
    "deep",
    "z2",
    "kitap",
    "istanbul",
    "çödé",
    "with space",
    "UPPER",
    "lower",
    "ig/sub",
    "d/f/g",
    "h/i/j",
    "toml",
    "conf toml",
    "a b",
    "zeta",
    "link",
    "pipe",
    "sock",
    "broken",
    "Documents",
    "doc",
    "~",
    "\u{0130}",
];

struct Rig {
    engine: Engine,
    fs: Arc<Filesystem>,
}

fn rig(settings: Settings, usage: &Arc<Usage>) -> Rig {
    let fs = Arc::new(Filesystem::new(settings));
    let engine = Engine::new(
        Registry::new()
            .provider(fs.clone())
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Navigate))
            .usage(Arc::clone(usage)),
    );
    assert!(
        fs.wait_ready(Duration::from_secs(20)),
        "walk never finished"
    );
    Rig { engine, fs }
}

#[allow(clippy::too_many_arguments)]
fn render(
    out: &mut String,
    rig: &Rig,
    root: &Path,
    label: &str,
    by: Order,
    domain: Option<&str>,
    scope: Option<&str>,
    text: &str,
) {
    let last = std::sync::Mutex::new(None);
    let outcome = rig
        .engine
        .query_ordered(text, domain, scope, by, &Cancel::new(), &|s| {
            *last.lock().unwrap() = Some(s)
        });
    let strip = |s: &str| s.replace(root.to_str().unwrap(), "$ROOT");
    let _ = writeln!(
        out,
        "== {label} {by:?} domain={domain:?} scope={:?} text={text:?} partial={} error={:?}",
        scope.map(&strip),
        outcome.partial,
        outcome.error.as_deref().map(&strip)
    );
    if let Some(snapshot) = last.into_inner().unwrap() {
        assert_eq!(snapshot.items.len(), snapshot.ranks.len());
        for (item, rank) in snapshot.items.iter().zip(&snapshot.ranks) {
            let actions: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
            let _ = writeln!(
                out,
                "{} | {} | {actions:?} | {rank:?}",
                strip(&item.id),
                strip(&item.label)
            );
        }
    }
}

fn everything(workers: usize) -> String {
    let dir = tempfile::tempdir().unwrap();
    // Resolve the temp dir, so ids and the root agree whatever /tmp is.
    let root: PathBuf = dir.path().canonicalize().unwrap();
    fixture(&root);
    let mut out = String::new();

    let usage = Arc::new(Usage::in_memory().with_clock(frozen));
    for (rel, uses, days_ago) in [
        ("bulk/item0249.txt", 5, 0),
        ("bulk/item0001.txt", 2, 3),
        ("a/config", 3, 10),
        ("Projects/manifold/README.org", 9, 1),
        ("zeta.txt", 1, 60),
        ("d/e/config.toml", 4, 0),
        ("Café/résumé.txt", 2, 2),
        ("tie3/same.log", 6, 0),
    ] {
        for _ in 0..uses {
            usage.record_at(root.join(rel).to_str().unwrap(), FROZEN - days_ago * DAY);
        }
    }
    // Used, then gone: the ranked list must skip it the same way.
    usage.record_at(root.join("gone/away.txt").to_str().unwrap(), FROZEN);

    let mut settings = Settings::new(Some(root.clone()));
    settings.limits.walk_workers = workers;
    settings.extra_ignore = vec!["*.bin".into(), "tie9/".into()];
    let single = rig(settings, &usage);
    for by in [Order::Ranked, Order::Stable] {
        for text in TEXTS {
            render(&mut out, &single, &root, "one-root", by, None, None, text);
            render(
                &mut out,
                &single,
                &root,
                "one-root",
                by,
                Some("files"),
                None,
                text,
            );
        }
    }
    // Browsing: folders are listed, then filtered by the text.
    for scope in [
        "",
        "a",
        "d",
        "ig",
        "ig/sub",
        "Documents",
        "d/e",
        "bulk",
        ".config",
    ] {
        let scope = root.join(scope);
        let scope = scope.to_str().unwrap().trim_end_matches('/').to_string();
        for by in [Order::Ranked, Order::Stable] {
            for text in ["", ".", "c", "conf", "re", "item00", "x"] {
                render(
                    &mut out,
                    &single,
                    &root,
                    "browse",
                    by,
                    None,
                    Some(&scope),
                    text,
                );
            }
        }
    }

    // The same file under overlapping and repeated roots is one result.
    let mut overlapping = Settings::new(Some(root.clone()));
    overlapping.limits.walk_workers = workers;
    overlapping.roots = vec![
        root.clone(),
        root.join("d"),
        root.clone(),
        root.join("ig/sub"),
    ];
    let overlapping = rig(overlapping, &usage);
    for by in [Order::Ranked, Order::Stable] {
        for text in [
            "conf", "config", "cfg", "same", "ok", "txt", "e/conf", "deep",
        ] {
            render(
                &mut out,
                &overlapping,
                &root,
                "overlap",
                by,
                None,
                None,
                text,
            );
        }
    }

    // Two disjoint roots, and a root list in the other order.
    let mut two = Settings::new(Some(root.clone()));
    two.limits.walk_workers = workers;
    two.roots = vec![root.join("tie1"), root.join("a"), root.join("h")];
    let two_a = rig(two.clone(), &usage);
    two.roots.reverse();
    let two_b = rig(two, &usage);
    for by in [Order::Ranked, Order::Stable] {
        for text in ["same", "conf", "pipe", "config", "l", ""] {
            render(&mut out, &two_a, &root, "two", by, None, None, text);
            render(
                &mut out,
                &two_b,
                &root,
                "two-reversed",
                by,
                None,
                None,
                text,
            );
        }
    }
    // A short cut and a small chunk, so partial and the cut are exercised
    // with many chunks.
    let mut small = Settings::new(Some(root.clone()));
    small.limits.walk_workers = workers;
    small.limits.max_results = 7;
    small.limits.chunk_size = 5;
    let small = rig(small, &usage);
    for by in [Order::Ranked, Order::Stable] {
        for text in ["conf", "item", "same", "txt", "zzzz"] {
            render(&mut out, &small, &root, "small-cut", by, None, None, text);
        }
    }
    drop((single.fs, overlapping.fs, two_a.fs, two_b.fs, small.fs));
    out
}

#[test]
fn the_answers_are_exactly_what_v0_3_3_gave() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/v0.3.3.txt");
    if std::env::var_os("GOLDEN_UPDATE").is_some() {
        std::fs::write(&path, everything(4)).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).expect("golden file is checked in");
    // The walk may run on any number of threads: chunks arrive in any order,
    // and the answers must not show it.
    for workers in [1, 4, 8] {
        let got = everything(workers);
        if got != want {
            // Say where, not only that.
            let first = got
                .lines()
                .zip(want.lines())
                .position(|(g, w)| g != w)
                .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
            panic!(
                "{workers} workers: answers differ from v0.3.3 at line {}:\n  got:  {:?}\n  want: {:?}",
                first + 1,
                got.lines().nth(first),
                want.lines().nth(first)
            );
        }
    }
}
