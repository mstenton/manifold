//! What kind of file a file or folder is: the describer that adds `mime` and
//! an icon name from the system's shared-mime-info data.
//!
//! It lives here, not in the filesystem plugin, because the knowledge is the
//! freedesktop one; the filesystem plugin does not know it exists. It decides
//! from what the item is (a file or folder with a `path`), so a file another
//! provider made is described the same way.

use crate::mime::Mimes;
use manifold_core::{Described, Describer, Item};
use manifold_domains::files::{self, prop};
use std::path::Path;
use std::sync::Arc;

pub struct FileTypes {
    mimes: Arc<Mimes>,
}

impl FileTypes {
    pub fn new(mimes: Arc<Mimes>) -> Self {
        FileTypes { mimes }
    }
}

impl Describer for FileTypes {
    fn name(&self) -> &str {
        "file-types"
    }

    fn diagnose(&self) -> Vec<manifold_core::protocol::Check> {
        use manifold_core::protocol::Check;
        let db = self.mimes.get();
        vec![if db.read.is_empty() {
            Check::missing(
                "file types",
                "no mime/globs2 in XDG_DATA_HOME or XDG_DATA_DIRS (shared-mime-info is not installed)",
                "files have no type or icon, and no 'open with' choices",
            )
        } else {
            Check::ok(
                "file types",
                format!(
                    "{} name patterns from {} director{}",
                    db.patterns(),
                    db.read.len(),
                    if db.read.len() == 1 { "y" } else { "ies" }
                ),
            )
        }]
    }

    fn listed(&self, item: &Item) -> Described {
        let Some(path) = files::path_of(item) else {
            return Described::default();
        };
        let mut said = Described::default();
        // What the provider set stays the provider's: a clash would cost the
        // whole item its actions, so a describer that can see one steps aside.
        let own_icon = item.icon.is_some();
        if files::is_folder(item) {
            if !own_icon {
                said.icon = Some("folder".into());
            }
            return said;
        }
        let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str()) else {
            return said;
        };
        let db = self.mimes.get();
        if let Some(mime) = db.guess(name) {
            if !item.properties.contains_key(prop::MIME) {
                said = said.property(prop::MIME, mime);
            }
            if !own_icon {
                said.icon = Some(crate::mime::MimeDb::icon_for(mime));
            }
        }
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::MimeDb;

    fn types() -> FileTypes {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("mime")).unwrap();
        std::fs::write(dir.path().join("mime/globs2"), "50:text/x-rust:*.rs\n").unwrap();
        FileTypes::new(Arc::new(Mimes::new(MimeDb::load(&[dir
            .path()
            .to_path_buf()]))))
    }

    fn file(path: &str) -> Item {
        files::item(path, path, None, "x", None, false)
    }

    #[test]
    fn a_file_says_its_type_and_icon_from_its_name() {
        let said = types().listed(&file("/home/u/main.rs"));
        assert_eq!(said.properties["mime"].as_str(), Some("text/x-rust"));
        assert_eq!(said.icon.as_deref(), Some("text-x-rust"));
    }

    #[test]
    fn a_folder_has_a_folder_icon_and_no_type() {
        let folder = files::item("/home/u/src", "/home/u/src", None, "src", None, true);
        let said = types().listed(&folder);
        assert_eq!(said.icon.as_deref(), Some("folder"));
        assert!(said.properties.is_empty());
    }

    #[test]
    fn a_name_that_says_nothing_and_a_non_file_are_left_alone() {
        assert!(types().listed(&file("/home/u/README")).is_empty());
        assert!(
            types()
                .listed(&Item::new("a", "apps", "app", "A"))
                .is_empty()
        );
    }

    #[test]
    fn what_the_provider_set_is_not_claimed_again() {
        let mut item = file("/home/u/main.rs");
        item.icon = Some("mine".into());
        item.properties.insert(
            "mime".into(),
            manifold_core::Item::new("a", "b", "c", "d").label.into(),
        );
        let said = types().listed(&item);
        assert!(said.is_empty(), "{said:?}");
    }
}
