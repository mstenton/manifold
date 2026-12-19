//! Looking at one folder directly: the top of a root, or inside a folder the
//! user entered. These are live reads of the directory (cheap and always
//! current), not served from the walk.

use manifold_core::{Cancel, Candidate, Item};
use manifold_domains::files;
use std::path::Path;

/// Whether something found in a folder is a folder (`Some(true)`), a file
/// (`Some(false)`), or neither (`None`: a broken link, a pipe, a socket, a
/// device). `kind` is what the directory entry itself says, which costs no
/// system call; only a link is followed (one `stat`, for its target), so a link
/// to a folder is a folder and a link to nothing is skipped. The walk and the
/// folder listing both use this, so they cannot disagree.
pub fn dir_or_file(path: &Path, kind: Option<std::fs::FileType>) -> Option<bool> {
    match kind {
        Some(kind) if kind.is_dir() => Some(true),
        Some(kind) if kind.is_file() => Some(false),
        Some(kind) if !kind.is_symlink() => None,
        // A link, or an entry that could not say: ask about it (following links).
        _ => {
            let target = std::fs::metadata(path).ok()?;
            if target.is_dir() {
                Some(true)
            } else if target.is_file() {
                Some(false)
            } else {
                None
            }
        }
    }
}

/// Build the item for a path. `home` is only used to show `~` in `detail`.
pub fn item_for(path: &Path, is_dir: bool, home: Option<&Path>) -> Option<Item> {
    let path_str = path.to_str()?;
    // `/` has no file name; it is called what everyone calls it.
    let label = match path.file_name() {
        Some(name) => name.to_str()?,
        None if path == Path::new("/") => "/",
        None => return None,
    };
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
///
/// A folder that cannot be read is an error naming it, not an empty list. An
/// entry in it that cannot be read is skipped and counted (`unreadable`); a
/// broken link or a special file is skipped on purpose and not counted.
pub fn children(
    dir: &Path,
    text: &str,
    home: Option<&Path>,
    cancel: &Cancel,
) -> Result<Listing, String> {
    let read = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {}", dir.display(), reason(&e)))?;
    let show_hidden = text.starts_with('.');
    let mut out = Vec::new();
    let mut unreadable = 0;
    for entry in read {
        if cancel.is_cancelled() {
            return Ok(Listing::default());
        }
        let Ok(entry) = entry else {
            unreadable += 1;
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') && !show_hidden {
            continue;
        }
        let path = entry.path();
        // Follow symlinks; skip broken ones and anything that isn't a file or folder.
        let Some(is_dir) = dir_or_file(&path, entry.file_type().ok()) else {
            continue;
        };
        if let Some(item) = item_for(&path, is_dir, home) {
            let group = if text.trim().is_empty() {
                1 + u32::from(!is_dir)
            } else {
                0
            };
            out.push(Candidate::new(item).group(group));
        }
    }
    Ok(Listing {
        candidates: out,
        unreadable,
    })
}

/// What was inside a folder.
#[derive(Default)]
pub struct Listing {
    pub candidates: Vec<Candidate>,
    /// Entries the folder listed but that could not be read.
    pub unreadable: usize,
}

/// An I/O error without the operating system's code in brackets.
fn reason(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "permission denied".into(),
        std::io::ErrorKind::NotFound => "no such folder".into(),
        _ => e.to_string(),
    }
}
