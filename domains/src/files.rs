//! The files domain: files and folders.
//!
//! An item of type `file` or `folder` carries:
//! - `path`: its absolute path (the item's `id` is the same string for items
//!   made by the filesystem plugin, but anything that has a `path` property
//!   of the right type is a file or folder, whoever made it),
//!
//! and the stored relation `folder`: the folder containing it, when known (its
//! target is that folder's id).
//!
//! Actions: a folder can be *entered* (look inside it; this is its default) and
//! *opened* (in whatever the system uses to show folders); a file can be
//! *opened* (with its default handler; this is its default). Who carries these out is not this crate's business.

use manifold_core::{Action, Adapter, Item, Relation};
use serde_json::Value;

pub const DOMAIN: &str = "files";
pub const TYPE_FILE: &str = "file";
pub const TYPE_FOLDER: &str = "folder";

pub const ACTION_OPEN: &str = "open";
pub const ACTION_ENTER: &str = "enter";
/// Open a file with an app the user picks: an action on a pair (the file and
/// an app from the file's `open-with` relation).
pub const ACTION_OPEN_WITH: &str = "open-with";

/// The relation from a file or folder to the folder containing it.
pub const RELATION_FOLDER: &str = "folder";

/// The relation from a file to the apps that can open it (queried: the apps
/// provider answers it, a describer puts it on files that have any).
pub const RELATION_OPEN_WITH: &str = "open-with";

/// The properties of a file or folder item. `path` comes from whoever made
/// the item; the rest are described on (listed tier) by whoever knows them.
pub mod prop {
    pub const PATH: &str = "path";
    /// Extension of a file's name, lowercase, without the dot (when it has one).
    pub const EXT: &str = "ext";
    /// `true` for a name that starts with a dot (absent otherwise).
    pub const HIDDEN: &str = "hidden";
    /// Bytes, for a file.
    pub const SIZE: &str = "size";
    /// Last modified, seconds since the epoch.
    pub const MTIME: &str = "mtime";
    /// Unix permission bits (`mode & 0o7777`, as a number).
    pub const MODE: &str = "mode";
    /// `true` for a symbolic link (absent otherwise); the other values are of its target.
    pub const SYMLINK: &str = "symlink";
    /// The MIME type the file's name says (`text/x-shellscript`), when it says one.
    pub const MIME: &str = "mime";
    // The detail tier: what costs a read to find out.
    /// The type the file's first bytes say (`image/png`), whatever its name says.
    pub const CONTENT_TYPE: &str = "content_type";
    /// Pixels, for an image.
    pub const WIDTH: &str = "width";
    pub const HEIGHT: &str = "height";
    /// `native` for an executable program, `script` for one that starts `#!`
    /// (absent otherwise): what running it would do.
    pub const RUNS: &str = "runs";
}

/// The absolute path of a file or folder item, if it has one.
pub fn path_of(item: &Item) -> Option<&str> {
    if item.domain != DOMAIN || !matches!(item.kind.as_str(), TYPE_FILE | TYPE_FOLDER) {
        return None;
    }
    item.properties
        .get(prop::PATH)
        .and_then(Value::as_str)
        .filter(|p| p.starts_with('/'))
}

/// A folder as people write it: `~/Projects` rather than `/home/me/Projects`.
pub fn display(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Where a file or folder is, for a client to show under its name
/// (`~/Projects`): the folder holding it, from its `path`. Rows do not carry
/// this text, so clients build it with this one function.
pub fn location(item: &Item, home: Option<&std::path::Path>) -> Option<String> {
    let parent = std::path::Path::new(path_of(item)?).parent()?;
    Some(display(parent, home))
}

pub fn is_folder(item: &Item) -> bool {
    item.domain == DOMAIN && item.kind == TYPE_FOLDER
}

/// A file or folder item. The only place the property layout is written.
/// `detail` is how the location is shown to people (for example `~/Projects`).
pub fn item(
    id: &str,
    path: &str,
    parent: Option<&str>,
    label: &str,
    subtitle: Option<String>,
    folder: bool,
) -> Item {
    let kind = if folder { TYPE_FOLDER } else { TYPE_FILE };
    let mut item = Item::new(id, DOMAIN, kind, label);
    item.subtitle = subtitle;
    item.properties
        .insert(prop::PATH.into(), Value::String(path.into()));
    if let Some(parent) = parent {
        item.relations
            .push(Relation::stored(RELATION_FOLDER, parent));
    }
    item
}

/// Offers `enter` (folders only), `open` for files and folders that have a
/// path, whoever provided them, and `open-with` for a file that has the
/// `open-with` relation.
pub struct FilesAdapter;

impl Adapter for FilesAdapter {
    fn name(&self) -> &str {
        "files"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        if path_of(item).is_none() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if is_folder(item) {
            actions.push(Action::new(ACTION_ENTER, "Enter").as_default());
            actions.push(Action::new(ACTION_OPEN, "Open"));
        } else {
            actions.push(Action::new(ACTION_OPEN, "Open").as_default());
            // Only where there is something to choose from: the file has the
            // relation (a describer put it there because some app opens it).
            if item.relations.iter().any(|r| r.name == RELATION_OPEN_WITH) {
                actions.push(
                    Action::new(ACTION_OPEN_WITH, "Open with…").with_relation(RELATION_OPEN_WITH),
                );
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_with_is_offered_to_a_file_that_has_the_relation_and_names_it() {
        let mut file = item("/a/x.md", "/a/x.md", None, "x.md", None, false);
        assert_eq!(ids(&file), ["open"]);
        file.relations.push(Relation::queried(RELATION_OPEN_WITH));
        assert_eq!(ids(&file), ["open", "open-with"]);
        let pair = FilesAdapter.actions(&file).pop().unwrap();
        assert_eq!(pair.with.as_deref(), Some("open-with"));
        assert!(!pair.default, "plain open stays the default");
        // A folder is not opened with an app of the user's choosing.
        let mut folder = item("/a", "/a", None, "a", None, true);
        folder.relations.push(Relation::queried(RELATION_OPEN_WITH));
        assert_eq!(ids(&folder), ["enter", "open"]);
    }

    fn ids(item: &Item) -> Vec<String> {
        FilesAdapter
            .actions(item)
            .into_iter()
            .map(|a| a.id)
            .collect()
    }

    #[test]
    fn a_folder_can_be_entered_then_opened_and_a_file_only_opened() {
        let folder = item("/a/b", "/a/b", Some("/a"), "b", None, true);
        let file = item("/a/c.txt", "/a/c.txt", Some("/a"), "c.txt", None, false);
        assert_eq!(ids(&folder), ["enter", "open"]);
        assert_eq!(ids(&file), ["open"]);
    }

    #[test]
    fn actions_follow_type_and_properties_not_the_provider() {
        // A folder made by hand under another id, as a script might.
        let mut custom = Item::new("proj:x", DOMAIN, TYPE_FOLDER, "X");
        assert!(ids(&custom).is_empty(), "no path, no actions");
        custom
            .properties
            .insert(prop::PATH.into(), Value::String("/home/u/x".into()));
        assert_eq!(ids(&custom), ["enter", "open"]);
        assert_eq!(path_of(&custom), Some("/home/u/x"));
        // The same properties on another domain's item mean nothing here.
        custom.domain = "apps".into();
        assert!(ids(&custom).is_empty());
    }

    #[test]
    fn relative_paths_are_not_paths_we_act_on() {
        let mut custom = Item::new("x", DOMAIN, TYPE_FILE, "x");
        custom
            .properties
            .insert(prop::PATH.into(), Value::String("relative/x".into()));
        assert!(path_of(&custom).is_none());
    }
}
