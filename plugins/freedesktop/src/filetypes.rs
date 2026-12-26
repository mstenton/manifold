//! What kind of file a file or folder is: the describer that adds `mime` and
//! an icon name from the system's shared-mime-info data.
//!
//! It lives here, not in the filesystem plugin, because the knowledge is the
//! freedesktop one; the filesystem plugin does not know it exists. It decides
//! from what the item is (a file or folder with a `path`), so a file another
//! provider made is described the same way.

use crate::desktop::Desktop;
use manifold_core::{Answer, Described, Describer, Filter, Item, Relation, RelationSpec, Sketch};
use manifold_domains::apps;
use manifold_domains::files::{self, prop};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub struct FileTypes {
    desktop: Arc<Desktop>,
}

impl FileTypes {
    pub fn new(desktop: Arc<Desktop>) -> Self {
        FileTypes { desktop }
    }
}

impl Describer for FileTypes {
    fn name(&self) -> &str {
        "file-types"
    }

    fn diagnose(&self) -> Vec<manifold_core::protocol::Check> {
        use manifold_core::protocol::Check;
        let db = self.desktop.mimes.get();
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

    fn relations(&self) -> Vec<RelationSpec> {
        vec![RelationSpec::new(
            apps::RELATION_OPENS,
            "Opens",
            Answer::Filter {
                domain: files::DOMAIN.into(),
            },
        )]
    }

    /// The files an app opens: the other direction of `open-with`, by the same
    /// rule (`State::handlers`), so the two always agree. A file's type comes
    /// from its name; each distinct type is decided once.
    fn filter(&self, item: &Item, relation: &str) -> Option<Filter> {
        if relation != apps::RELATION_OPENS {
            return None;
        }
        let state = self.desktop.state();
        let app = *state.by_id.get(&item.id)?;
        let db = self.desktop.mimes.get();
        let decided: Mutex<HashMap<String, bool>> = Mutex::default();
        Some(Filter::new(move |sketch: &Sketch| {
            if sketch.kind != files::TYPE_FILE {
                return false;
            }
            let Some(mime) = db.guess(sketch.name) else {
                return false;
            };
            if let Some(&known) = decided.lock().unwrap_or_else(|e| e.into_inner()).get(mime) {
                return known;
            }
            let opens = state.handlers(&db, mime).iter().any(|h| h.app == app);
            decided
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(mime.to_string(), opens);
            opens
        }))
    }

    fn listed(&self, item: &Item) -> Described {
        if item.domain == apps::DOMAIN {
            // An app that says what it opens has the relation.
            let state = self.desktop.state();
            let mut said = Described::default();
            if let Some(&n) = state.by_id.get(&item.id)
                && !state.index.apps[n].mimes.is_empty()
                && !item
                    .relations
                    .iter()
                    .any(|r| r.name == apps::RELATION_OPENS)
            {
                said.relations.push(Relation::queried(apps::RELATION_OPENS));
            }
            return said;
        }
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
        let db = self.desktop.mimes.get();
        if let Some(mime) = db.guess(name) {
            if !item.properties.contains_key(prop::MIME) {
                said = said.property(prop::MIME, mime);
            }
            if !own_icon {
                said.icon = Some(crate::mime::MimeDb::icon_for(mime));
            }
            // Offered only where there is something to choose from.
            if !item
                .relations
                .iter()
                .any(|r| r.name == files::RELATION_OPEN_WITH)
                && !self.desktop.state().handlers(&db, mime).is_empty()
            {
                said.relations
                    .push(Relation::queried(files::RELATION_OPEN_WITH));
            }
        }
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;

    /// A private desktop: one `.rs` glob, two apps that open Rust and plain
    /// text, a `mimeapps.list` choosing the second for Rust.
    struct Rig {
        _dir: tempfile::TempDir,
        types: FileTypes,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let (data, config) = (dir.path().join("data"), dir.path().join("config"));
        std::fs::create_dir_all(data.join("mime")).unwrap();
        std::fs::create_dir_all(data.join("applications")).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            data.join("mime/globs2"),
            "50:text/x-rust:*.rs\n50:text/plain:*.txt\n50:image/png:*.png\n",
        )
        .unwrap();
        std::fs::write(data.join("mime/subclasses"), "text/x-rust text/plain\n").unwrap();
        for (id, name, mime) in [
            ("edit.desktop", "Edit", "text/plain;"),
            ("rusty.desktop", "Rusty", "text/x-rust;"),
        ] {
            std::fs::write(
                data.join("applications").join(id),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\nMimeType={mime}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            config.join("mimeapps.list"),
            "[Default Applications]\ntext/x-rust=edit.desktop;\n",
        )
        .unwrap();
        let env = Env {
            xdg_data_home: Some(data.display().to_string()),
            xdg_data_dirs: Some("/nonexistent".into()),
            xdg_config_home: Some(config.display().to_string()),
            xdg_config_dirs: Some("/nonexistent".into()),
            ..Env::default()
        };
        Rig {
            types: FileTypes::new(Desktop::new(env)),
            _dir: dir,
        }
    }

    fn file(path: &str) -> Item {
        files::item(path, path, None, "x", None, false)
    }

    #[test]
    fn a_file_says_its_type_and_icon_from_its_name() {
        let said = rig().types.listed(&file("/home/u/main.rs"));
        assert_eq!(said.properties["mime"].as_str(), Some("text/x-rust"));
        assert_eq!(said.icon.as_deref(), Some("text-x-rust"));
    }

    #[test]
    fn a_file_with_apps_that_open_it_has_the_open_with_relation_and_one_without_does_not() {
        let r = rig();
        let said = r.types.listed(&file("/home/u/main.rs"));
        assert_eq!(said.relations, [Relation::queried("open-with")]);
        // A type no app opens (png): typed, but nothing to choose from.
        let png = r.types.listed(&file("/home/u/a.png"));
        assert_eq!(png.properties["mime"].as_str(), Some("image/png"));
        assert!(png.relations.is_empty());
    }

    #[test]
    fn a_folder_has_a_folder_icon_and_no_type() {
        let folder = files::item("/home/u/src", "/home/u/src", None, "src", None, true);
        let said = rig().types.listed(&folder);
        assert_eq!(said.icon.as_deref(), Some("folder"));
        assert!(said.properties.is_empty() && said.relations.is_empty());
    }

    #[test]
    fn a_name_that_says_nothing_and_a_non_file_are_left_alone() {
        let r = rig();
        assert!(r.types.listed(&file("/home/u/README")).is_empty());
        assert!(
            r.types
                .listed(&Item::new("a", "apps", "app", "A"))
                .is_empty()
        );
    }

    #[test]
    fn what_the_provider_set_is_not_claimed_again() {
        let mut item = file("/home/u/main.rs");
        item.icon = Some("mine".into());
        item.properties.insert("mime".into(), "x/y".into());
        item.relations.push(Relation::queried("open-with"));
        let said = rig().types.listed(&item);
        assert!(said.is_empty(), "{said:?}");
    }
}
