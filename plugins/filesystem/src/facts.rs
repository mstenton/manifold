//! What a file or folder is, as the disk says: the listed properties.
//!
//! This is a describer, not part of the provider, because a browse builds an
//! item for every entry of a folder (20,000 of them) and only the rows a query
//! keeps (at most 5,000, usually 200) are described: the stat is paid for
//! those. It decides from what the item is (a file or folder with a `path`),
//! so a path another provider made (a Lua script's folder) is described too.

use manifold_core::{Described, Describer, Item};
use manifold_domains::files::{self, prop};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub struct FileFacts;

impl Describer for FileFacts {
    fn name(&self) -> &str {
        "file-facts"
    }

    fn listed(&self, item: &Item) -> Described {
        let Some(path) = files::path_of(item) else {
            return Described::default();
        };
        facts(Path::new(path), files::is_folder(item))
    }
}

/// Stat `path` (once, or twice for a symbolic link) and say what is there.
fn facts(path: &Path, is_folder: bool) -> Described {
    let mut said = Described::default();
    let Ok(own) = std::fs::symlink_metadata(path) else {
        // Gone since it was listed: nothing to say.
        return said;
    };
    let link = own.file_type().is_symlink();
    let meta = if link {
        match std::fs::metadata(path) {
            Ok(target) => target,
            Err(_) => return said,
        }
    } else {
        own
    };
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.starts_with('.') {
            said = said.property(prop::HIDDEN, true);
        }
        if !is_folder
            && let Some((stem, ext)) = name.rsplit_once('.')
            && !stem.is_empty()
            && !ext.is_empty()
        {
            said = said.property(prop::EXT, ext.to_lowercase());
        }
    }
    if !is_folder {
        said = said.property(prop::SIZE, meta.size());
    }
    said = said
        .property(prop::MTIME, meta.mtime())
        .property(prop::MODE, meta.mode() & 0o7777);
    if link {
        said = said.property(prop::SYMLINK, true);
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn item_for(path: &Path) -> Item {
        crate::listing::item_for(path, path.is_dir()).unwrap()
    }

    #[test]
    fn a_file_says_its_extension_size_time_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Report.TXT");
        std::fs::write(&file, "hello").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let said = FileFacts.listed(&item_for(&file));
        let p = &said.properties;
        assert_eq!(p["ext"].as_str(), Some("txt"));
        assert_eq!(p["size"].as_u64(), Some(5));
        assert_eq!(p["mode"].as_u64(), Some(0o640));
        assert!(p["mtime"].as_i64().unwrap() > 1_600_000_000);
        assert!(!p.contains_key("hidden") && !p.contains_key("symlink"));
    }

    #[test]
    fn a_hidden_file_a_link_and_a_folder_say_what_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join(".profile");
        std::fs::write(&hidden, "").unwrap();
        let said = FileFacts.listed(&item_for(&hidden));
        assert_eq!(said.properties["hidden"].as_bool(), Some(true));
        assert!(
            !said.properties.contains_key("ext"),
            "a dotfile has no extension"
        );

        let link = dir.path().join("link.md");
        let real = dir.path().join("real.bin");
        std::fs::write(&real, "abcd").unwrap();
        symlink(&real, &link).unwrap();
        let said = FileFacts.listed(&item_for(&link));
        assert_eq!(said.properties["symlink"].as_bool(), Some(true));
        assert_eq!(
            said.properties["size"].as_u64(),
            Some(4),
            "the target's size"
        );

        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let said = FileFacts.listed(&item_for(&sub));
        assert!(said.properties.contains_key("mtime") && said.properties.contains_key("mode"));
        assert!(!said.properties.contains_key("size") && !said.properties.contains_key("ext"));
    }

    #[test]
    fn what_is_not_a_file_item_or_has_gone_is_left_alone() {
        let other = Item::new("x", "apps", "app", "X");
        assert!(FileFacts.listed(&other).is_empty());
        let gone = files::item(
            "/no/such/x.txt",
            "/no/such/x.txt",
            None,
            "x.txt",
            None,
            false,
        );
        assert!(FileFacts.listed(&gone).is_empty());
    }
}
