//! What a file name says about its type, from the system's shared-mime-info
//! data (`globs2`, `aliases`, `subclasses` under each `mime/` data directory).
//!
//! This is the plugin's own reader (about sixty lines of real work) because the
//! crates that do the same cost more than they save: `mime_guess` has names that
//! differ from the freedesktop ones, `xdg-mime` takes 21 µs a name where this
//! takes 0.06 µs (docs/reviews/item-detail.org). What it does *not* do: globs
//! with wildcards inside (`core.*`, `*~`), and sniffing content.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// The mime database as it is now, swapped for a new one when the system's
/// data changes (see `Desktop`). Describers and the open-with index read
/// through it, so they all see the same one.
#[derive(Default)]
pub struct Mimes {
    current: std::sync::RwLock<std::sync::Arc<MimeDb>>,
}

impl Mimes {
    pub fn new(db: MimeDb) -> Self {
        Mimes {
            current: std::sync::RwLock::new(std::sync::Arc::new(db)),
        }
    }

    pub fn get(&self) -> std::sync::Arc<MimeDb> {
        std::sync::Arc::clone(&self.current.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn replace(&self, db: MimeDb) {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = std::sync::Arc::new(db);
    }
}

#[derive(Debug, Default)]
pub struct MimeDb {
    /// `*.ext` globs by lowercase suffix (`txt`, `tar.gz`): mime, weight.
    ext: HashMap<String, (String, i32)>,
    /// Whole names (`Makefile`).
    literal: HashMap<String, (String, i32)>,
    /// Alias name to the canonical name.
    alias: HashMap<String, String>,
    /// Type to the types it is a kind of.
    parents: HashMap<String, Vec<String>>,
    /// Directories that had a `globs2`.
    pub read: Vec<PathBuf>,
}

impl MimeDb {
    /// Read every `mime/` directory under `data_dirs` (most important first,
    /// as `XDG_DATA_HOME` then `XDG_DATA_DIRS`). A heavier weight wins over a
    /// lighter one; at the same weight the earlier directory wins.
    pub fn load(data_dirs: &[PathBuf]) -> MimeDb {
        let mut db = MimeDb::default();
        for dir in data_dirs {
            let mime = dir.join("mime");
            let Ok(globs) = std::fs::read_to_string(mime.join("globs2")) else {
                continue;
            };
            db.read.push(mime.clone());
            db.add_globs(&globs);
            if let Ok(text) = std::fs::read_to_string(mime.join("aliases")) {
                for line in text.lines() {
                    if let Some((alias, canonical)) = line.split_once(' ') {
                        db.alias
                            .entry(alias.to_string())
                            .or_insert_with(|| canonical.to_string());
                    }
                }
            }
            if let Ok(text) = std::fs::read_to_string(mime.join("subclasses")) {
                for line in text.lines() {
                    if let Some((kind, parent)) = line.split_once(' ') {
                        let list = db.parents.entry(kind.to_string()).or_default();
                        if !list.iter().any(|p| p == parent) {
                            list.push(parent.to_string());
                        }
                    }
                }
            }
        }
        db
    }

    fn add_globs(&mut self, text: &str) {
        for line in text.lines() {
            if line.starts_with('#') {
                continue;
            }
            // weight:mime:glob[:flags]
            let mut parts = line.splitn(4, ':');
            let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let weight: i32 = weight.parse().unwrap_or(50);
            let wild = |s: &str| s.contains(['*', '?', '[']);
            if let Some(suffix) = glob.strip_prefix("*.") {
                if !wild(suffix) {
                    put(&mut self.ext, suffix.to_lowercase(), mime, weight);
                }
            } else if !wild(glob) {
                put(&mut self.literal, glob.to_string(), mime, weight);
            }
        }
    }

    /// How many name patterns are known.
    pub fn patterns(&self) -> usize {
        self.ext.len() + self.literal.len()
    }

    /// The type a file's name says, if it says one.
    pub fn guess(&self, name: &str) -> Option<&str> {
        if let Some((mime, _)) = self.literal.get(name) {
            return Some(mime);
        }
        // Longest suffix first: `a.tar.gz` is `tar.gz` before it is `gz`.
        // Lowercased only when it has to be (a suffix glob is case-blind).
        let lower;
        let name = if name.bytes().any(|b| b.is_ascii_uppercase()) || !name.is_ascii() {
            lower = name.to_lowercase();
            lower.as_str()
        } else {
            name
        };
        let mut rest = &name[name.find('.')?..];
        while let Some(i) = rest.find('.') {
            rest = &rest[i + 1..];
            if let Some((mime, _)) = self.ext.get(rest) {
                return Some(mime);
            }
        }
        None
    }

    /// The canonical name of a type (an alias resolved).
    pub fn canonical<'a>(&'a self, mime: &'a str) -> &'a str {
        self.alias.get(mime).map_or(mime, String::as_str)
    }

    /// The type and every type it is a kind of (`text/x-rust` is also
    /// `text/plain`), canonical names, the type itself first.
    pub fn kinds_of(&self, mime: &str) -> Vec<String> {
        let mut out = vec![self.canonical(mime).to_string()];
        let mut seen: HashSet<String> = out.iter().cloned().collect();
        let mut at = 0;
        while at < out.len() {
            let current = out[at].clone();
            at += 1;
            let mut up: Vec<String> = self.parents.get(&current).cloned().unwrap_or_default();
            // Every text type is a kind of plain text, whether or not the data says so.
            if current.starts_with("text/") && current != "text/plain" {
                up.push("text/plain".into());
            }
            for parent in up {
                let parent = self.canonical(&parent).to_string();
                if seen.insert(parent.clone()) {
                    out.push(parent);
                }
            }
        }
        out
    }

    /// The name of a freedesktop icon for a type: `text/x-rust` is
    /// `text-x-rust` (themes fall back from there to `text-x-generic`).
    pub fn icon_for(mime: &str) -> String {
        mime.replace('/', "-")
    }
}

fn put(map: &mut HashMap<String, (String, i32)>, key: String, mime: &str, weight: i32) {
    match map.get(&key) {
        Some((_, have)) if *have >= weight => {}
        _ => {
            map.insert(key, (mime.to_string(), weight));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(files: &[(&str, &str)]) -> MimeDb {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("mime")).unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join("mime").join(name), text).unwrap();
        }
        MimeDb::load(&[dir.path().to_path_buf()])
    }

    const GLOBS: &str = "# comment\n\
        50:text/plain:*.txt\n\
        50:application/gzip:*.gz\n\
        50:application/x-compressed-tar:*.tar.gz\n\
        50:text/x-makefile:Makefile\n\
        50:image/jpeg:*.jpg\n\
        10:text/x-weak:*.dat\n\
        60:application/x-strong:*.dat\n\
        50:text/x-backup:*~\n\
        50:text/x-core:core.*\n";

    #[test]
    fn names_say_their_type_by_the_longest_suffix_and_without_regard_to_case() {
        let db = db(&[("globs2", GLOBS)]);
        assert_eq!(db.guess("notes.txt"), Some("text/plain"));
        assert_eq!(db.guess("PHOTO.JPG"), Some("image/jpeg"));
        assert_eq!(db.guess("a.tar.gz"), Some("application/x-compressed-tar"));
        assert_eq!(db.guess("a.gz"), Some("application/gzip"));
        assert_eq!(db.guess("a.b.txt"), Some("text/plain"));
        assert_eq!(db.guess("Makefile"), Some("text/x-makefile"));
        assert_eq!(
            db.guess("x.dat"),
            Some("application/x-strong"),
            "the heavier glob"
        );
    }

    #[test]
    fn a_name_that_says_nothing_has_no_type_and_wildcard_globs_are_not_read() {
        let db = db(&[("globs2", GLOBS)]);
        assert_eq!(db.guess("README"), None);
        assert_eq!(db.guess("file~"), None);
        assert_eq!(db.guess("core.1234"), None);
        assert_eq!(
            db.guess(".txt"),
            Some("text/plain"),
            "a dotfile named for its suffix"
        );
        assert_eq!(db.guess(""), None);
    }

    #[test]
    fn aliases_resolve_and_subclasses_and_plain_text_are_walked() {
        let db = db(&[
            ("globs2", GLOBS),
            ("aliases", "application/x-pdf application/pdf\n"),
            (
                "subclasses",
                "text/x-rust text/x-csrc\ntext/x-csrc text/x-source\napplication/xml text/plain\n",
            ),
        ]);
        assert_eq!(db.canonical("application/x-pdf"), "application/pdf");
        assert_eq!(db.kinds_of("application/x-pdf"), ["application/pdf"]);
        assert_eq!(
            db.kinds_of("text/x-rust"),
            ["text/x-rust", "text/x-csrc", "text/plain", "text/x-source"]
        );
        assert_eq!(
            db.kinds_of("application/xml"),
            ["application/xml", "text/plain"]
        );
    }

    #[test]
    fn the_earlier_data_directory_wins_at_equal_weight_and_a_heavier_one_wins_anywhere() {
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        for (dir, text) in [
            (&user, "50:text/x-user:*.foo\n40:text/x-user-light:*.bar\n"),
            (
                &system,
                "50:text/x-system:*.foo\n60:text/x-system-heavy:*.bar\n",
            ),
        ] {
            std::fs::create_dir_all(dir.path().join("mime")).unwrap();
            std::fs::write(dir.path().join("mime/globs2"), text).unwrap();
        }
        let db = MimeDb::load(&[user.path().to_path_buf(), system.path().to_path_buf()]);
        assert_eq!(db.guess("a.foo"), Some("text/x-user"));
        assert_eq!(db.guess("a.bar"), Some("text/x-system-heavy"));
        assert_eq!(db.read.len(), 2);
    }

    #[test]
    fn a_missing_database_gives_no_types_and_says_nothing_was_read() {
        let db = MimeDb::load(&[PathBuf::from("/no/such/dir")]);
        assert_eq!(db.guess("a.txt"), None);
        assert!(db.read.is_empty());
    }

    #[test]
    fn the_icon_name_is_the_type_with_a_dash() {
        assert_eq!(MimeDb::icon_for("text/x-rust"), "text-x-rust");
    }
}
