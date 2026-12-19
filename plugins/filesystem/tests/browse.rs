//! Browsing a folder lists what is in it. 0.3.4 reads each child's kind from the
//! directory entry instead of asking the filesystem about every one; this
//! compares the listing with one made the old way (a `metadata` call per child,
//! following links), over every kind of child there is.

use manifold_core::engine::Engine;
use manifold_core::{Cancel, Order, Registry};
use manifold_domains::files::FilesAdapter;
use manifold_plugin_filesystem::{Filesystem, Navigate, Settings};
use std::collections::BTreeMap;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::Arc;

fn fixture(dir: &Path) {
    let touch = |rel: &str| std::fs::write(dir.join(rel), "").unwrap();
    let mkdir = |rel: &str| std::fs::create_dir_all(dir.join(rel)).unwrap();
    let link =
        |target: &str, name: &str| std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
    for f in [
        "a.txt",
        "b",
        "c.rs",
        ".hidden",
        ".hidden.conf",
        "conf",
        "Conf.md",
        "x.y.z",
    ] {
        touch(f);
    }
    for d in ["dir", "dir.d", ".hiddendir", "empty"] {
        mkdir(d);
    }
    touch("dir/inside.txt");
    link("a.txt", "link-to-file");
    link("dir", "link-to-dir");
    link("link-to-dir", "link-to-link-to-dir");
    link("missing", "link-broken");
    link("loop-b", "loop-a");
    link("loop-a", "loop-b");
    link("self", "self");
    link(".hidden", ".link-hidden");
    link("/dev/null", "link-to-device");
    for (kind, name) in [("fifo", "pipe"), ("fifo", ".pipe")] {
        assert_eq!(kind, "fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    link("pipe", "link-to-pipe");
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
    link("sock", "link-to-sock");
    let mut raw = dir.join("bad-").into_os_string().into_vec();
    raw.push(0xff);
    std::fs::write(std::ffi::OsStr::from_bytes(&raw), "").unwrap();
    std::fs::create_dir(dir.join("locked")).unwrap();
    std::fs::set_permissions(
        dir.join("locked"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    for n in 0..120 {
        touch(&format!("many{n:03}.dat"));
    }
}

/// The listing the 0.3.3 way: (name, is_dir) for every child that is a file or
/// a folder after following links, hidden ones only when asked for.
fn old_way(dir: &Path, text: &str) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if name.starts_with('.') && !text.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() || meta.is_file() {
            out.insert(name, meta.is_dir());
        }
    }
    out
}

#[test]
fn browsing_lists_the_same_children_as_asking_about_each_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fixture(&root);
    let fs = Arc::new(Filesystem::new(Settings::new(Some(root.clone()))));
    let engine = Engine::new(
        Registry::new()
            .provider(fs)
            .unwrap()
            .adapter(Arc::new(FilesAdapter))
            .integrator(Arc::new(Navigate)),
    );
    let scope = root.to_str().unwrap();
    for text in ["", ".", ".h"] {
        let last = std::sync::Mutex::new(None);
        let outcome = engine.query_ordered(
            text,
            None,
            Some(scope),
            Order::Ranked,
            &Cancel::new(),
            &|s| *last.lock().unwrap() = Some(s),
        );
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let snap = last.into_inner().unwrap().expect("a snapshot");
        let got: BTreeMap<String, bool> = snap
            .items
            .iter()
            .map(|i| (i.label.clone(), i.kind == "folder"))
            .collect();
        let mut want = old_way(&root, text);
        if !text.is_empty() {
            // The core then keeps the children whose name matches the text.
            let mut scorer = manifold_core::Scorer::new(text);
            want.retain(|name, _| scorer.rate(name, [], None).is_some());
        }
        assert!(want.len() >= 4, "{text:?}: the fixture shows {want:?}");
        assert_eq!(got, want, "text {text:?}");
        // Folders list before files when nothing is typed.
        if text.is_empty() {
            let groups: Vec<u32> = snap.ranks.iter().map(|r| r.group).collect();
            assert!(groups.windows(2).all(|w| w[0] <= w[1]), "{groups:?}");
        }
    }
    // Put it back so the temporary folder can be removed.
    std::fs::set_permissions(
        root.join("locked"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
}
