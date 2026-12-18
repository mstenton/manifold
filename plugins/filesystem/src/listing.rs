//! Looking at one folder directly: the top of a root, or inside a folder the
//! user entered. These are live reads of the directory (cheap and always
//! current), not served from the walk.

use manifold_core::{Cancel, Candidate, Item};
use manifold_domains::files;
use std::path::Path;

/// Build the item for a path. `home` is only used to show `~` in `detail`.
pub fn item_for(path: &Path, is_dir: bool, home: Option<&Path>) -> Option<Item> {
    let path_str = path.to_str()?;
    let label = path.file_name()?.to_str()?;
    let parent = path.parent();
    let parent_str = parent.and_then(Path::to_str);
    let detail = parent.map(|p| display(p, home));
    Some(files::item(
        path_str, path_str, parent_str, label, detail, is_dir,
    ))
}

/// A folder as people write it: `~/Projects` rather than `/home/me/Projects`.
pub fn display(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What is directly inside `dir`, for the core to match against `text`.
/// Hidden entries are left out unless the text starts with a dot. With no
/// text, folders are group 1 and files group 2 (group 0 is left for what a
/// user declared, which lists first), so inside an entered folder
/// folders come first (the core ignores groups when nothing is scoped).
pub fn children(dir: &Path, text: &str, home: Option<&Path>, cancel: &Cancel) -> Vec<Candidate> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let show_hidden = text.starts_with('.');
    let mut out = Vec::new();
    for entry in read.flatten() {
        if cancel.is_cancelled() {
            return Vec::new();
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let path = entry.path();
        // Follow symlinks; skip broken ones and anything that isn't a file or folder.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            continue;
        }
        if let Some(item) = item_for(&path, is_dir, home) {
            let group = if text.trim().is_empty() {
                1 + u32::from(!is_dir)
            } else {
                0
            };
            out.push(Candidate::new(item).group(group));
        }
    }
    out
}
