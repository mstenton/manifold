//! What a file is, as its bytes say: the detail tier.
//!
//! The content type (`infer`, from the first bytes), an image's size
//! (`imagesize`), and whether an executable is a program or a script. Each
//! costs a read (64–118 µs cold), so a list of rows never asks: this runs for
//! `item --detail` and for one watched item. What is found is kept, keyed by
//! the file's identity as the disk gives it (path, modification time, size),
//! so a changed file is read again and an unchanged one never is.
//!
//! Describers see only what the provider made, so this cannot skip files whose
//! name already says their type; it reads the first bytes of every regular
//! file asked about, and `content_type` is a property of its own, not a
//! second opinion on `mime`.

use manifold_core::{Cached, Cancel, Described, Describer, Item};
use manifold_domains::files::{self, prop};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

/// How many files are remembered; the oldest go first.
const KEPT: usize = 2048;
/// How much of the start of a file is read.
const HEAD: usize = 8192;

#[derive(Default)]
pub struct FileDetail {
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    by_path: HashMap<String, (Stamp, Described)>,
    oldest_first: VecDeque<String>,
}

/// A file as the disk identifies it: when it changed and how big it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    mtime: (i64, i64),
    size: u64,
}

fn stamp_of(path: &str) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| Stamp {
        mtime: (meta.mtime(), meta.mtime_nsec()),
        size: meta.size(),
    })
}

impl FileDetail {
    pub fn new() -> Self {
        Self::default()
    }

    fn remember(&self, path: &str, stamp: Stamp, said: Described) {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept
            .by_path
            .insert(path.to_string(), (stamp, said))
            .is_none()
        {
            kept.oldest_first.push_back(path.to_string());
        }
        while kept.by_path.len() > KEPT {
            let Some(oldest) = kept.oldest_first.pop_front() else {
                break;
            };
            kept.by_path.remove(&oldest);
        }
    }

    /// How many files are remembered (for tests and `doctor`).
    pub fn remembered(&self) -> usize {
        self.kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_path
            .len()
    }
}

impl Describer for FileDetail {
    fn name(&self) -> &str {
        "file-detail"
    }

    fn cached_detail(&self, item: &Item) -> Cached {
        let Some(path) = files::path_of(item).filter(|_| !files::is_folder(item)) else {
            return Cached::NotApplicable;
        };
        let Some(stamp) = stamp_of(path) else {
            return Cached::NotApplicable;
        };
        match self
            .kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_path
            .get(path)
        {
            Some((known, said)) if *known == stamp => Cached::Ready(said.clone()),
            _ => Cached::Missing,
        }
    }

    fn detail(&self, item: &Item, cancel: &Cancel) -> Described {
        let Some(path) = files::path_of(item).filter(|_| !files::is_folder(item)) else {
            return Described::default();
        };
        // The stamp is taken before the read: if the file changes meanwhile,
        // the next look sees a different stamp and reads again.
        let Some(stamp) = stamp_of(path) else {
            return Described::default();
        };
        if cancel.is_cancelled() {
            return Described::default();
        }
        let said = read(Path::new(path));
        if !cancel.is_cancelled() {
            self.remember(path, stamp, said.clone());
        }
        said
    }
}

/// Read the start of the file and say what it is.
fn read(path: &Path) -> Described {
    let mut said = Described::default();
    let mut head = vec![0u8; HEAD];
    let Ok(mut file) = std::fs::File::open(path) else {
        return said;
    };
    let mut got = 0;
    while got < HEAD {
        match file.read(&mut head[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return said,
        }
    }
    head.truncate(got);
    if let Some(kind) = infer::get(&head) {
        said = said.property(prop::CONTENT_TYPE, kind.mime_type());
    }
    if imagesize::image_type(&head).is_ok()
        && let Ok(size) = imagesize::size(path)
    {
        said = said
            .property(prop::WIDTH, size.width as u64)
            .property(prop::HEIGHT, size.height as u64);
    }
    let executable = file
        .metadata()
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    if executable {
        if head.starts_with(b"\x7fELF") {
            said = said.property(prop::RUNS, "native");
        } else if head.starts_with(b"#!") {
            said = said.property(prop::RUNS, "script");
        }
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifold_domains::files::item;

    fn file(dir: &Path, name: &str, bytes: &[u8]) -> Item {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let p = path.to_str().unwrap();
        item(p, p, None, name, None, false)
    }

    // Smallest valid headers: PNG signature + IHDR (width 3, height 2).
    fn png() -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend([0, 0, 0, 3, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
        b.extend([0, 0, 0, 0]);
        b
    }

    #[test]
    fn an_image_says_its_content_type_and_size_whatever_it_is_called() {
        let dir = tempfile::tempdir().unwrap();
        let png = file(dir.path(), "picture.dat", &png());
        let said = FileDetail::new().detail(&png, &Cancel::new());
        assert_eq!(said.properties["content_type"].as_str(), Some("image/png"));
        assert_eq!(said.properties["width"].as_u64(), Some(3));
        assert_eq!(said.properties["height"].as_u64(), Some(2));
        assert!(!said.properties.contains_key("runs"));
    }

    #[test]
    fn an_executable_is_a_program_or_a_script_and_a_plain_file_is_neither() {
        let dir = tempfile::tempdir().unwrap();
        let d = FileDetail::new();
        let elf = file(dir.path(), "prog", b"\x7fELF\x02\x01\x01\0rest");
        let script = file(dir.path(), "run", b"#!/bin/sh\necho hi\n");
        let text = file(dir.path(), "notes", b"#!/bin/sh but not executable\n");
        for (item, mode) in [(&elf, 0o755), (&script, 0o755), (&text, 0o644)] {
            let path = files::path_of(item).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let runs = |i: &Item| {
            d.detail(i, &Cancel::new())
                .properties
                .get("runs")
                .and_then(|v| v.as_str().map(String::from))
        };
        assert_eq!(runs(&elf).as_deref(), Some("native"));
        assert_eq!(runs(&script).as_deref(), Some("script"));
        assert_eq!(runs(&text), None);
    }

    #[test]
    fn what_was_read_is_kept_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let d = FileDetail::new();
        let f = file(dir.path(), "a.dat", &png());
        assert!(matches!(d.cached_detail(&f), Cached::Missing));
        d.detail(&f, &Cancel::new());
        assert!(matches!(d.cached_detail(&f), Cached::Ready(_)));
        // A different size is a different file as far as the cache can tell.
        std::fs::write(files::path_of(&f).unwrap(), b"now plain text").unwrap();
        assert!(matches!(d.cached_detail(&f), Cached::Missing));
        let said = d.detail(&f, &Cancel::new());
        assert!(said.is_empty(), "{said:?}");
        assert!(matches!(d.cached_detail(&f), Cached::Ready(_)));
    }

    #[test]
    fn folders_and_vanished_files_have_no_detail_and_a_cancelled_read_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let d = FileDetail::new();
        let folder = item("/x", dir.path().to_str().unwrap(), None, "d", None, true);
        assert!(matches!(d.cached_detail(&folder), Cached::NotApplicable));
        let gone = item("/g", "/nonexistent/file.png", None, "g", None, false);
        assert!(matches!(d.cached_detail(&gone), Cached::NotApplicable));
        let f = file(dir.path(), "b.dat", &png());
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(d.detail(&f, &cancel).is_empty());
        assert_eq!(d.remembered(), 0);
    }

    #[test]
    fn the_oldest_are_forgotten_past_the_limit() {
        let d = FileDetail::new();
        let stamp = Stamp {
            mtime: (0, 0),
            size: 0,
        };
        for n in 0..KEPT + 10 {
            d.remember(&format!("/f{n}"), stamp, Described::default());
        }
        assert_eq!(d.remembered(), KEPT);
        let kept = d.kept.lock().unwrap();
        assert!(!kept.by_path.contains_key("/f0"));
        assert!(kept.by_path.contains_key(&format!("/f{}", KEPT + 9)));
    }
}
