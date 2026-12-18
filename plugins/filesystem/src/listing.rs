//! Looking at one folder directly: the top of a root, or inside a folder the
//! user entered. These are live reads of the directory (cheap and always
//! current), not served from the walk.

use manifold_core::{Cancel, Item, Matcher};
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

/// What is directly inside `dir`, matched against `text`. Hidden entries are
/// left out unless the text starts with a dot. With no text, folders sort
/// ahead of files (score 1 against 0).
pub fn children(dir: &Path, text: &str, home: Option<&Path>, cancel: &Cancel) -> Vec<(Item, u32)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut matcher = Matcher::new(text);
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
        let Some(score) = matcher.score(name) else {
            continue;
        };
        let score = if matcher.is_empty() {
            u32::from(is_dir)
        } else {
            score
        };
        if let Some(item) = item_for(&path, is_dir, home) {
            out.push((item, score));
        }
    }
    out
}
