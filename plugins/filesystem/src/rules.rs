//! What the walk leaves out besides what `.gitignore` files say.

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::Path;

/// Skipped everywhere by default: version-control internals, caches, trash
/// and build output. Gitignore syntax: a bare name matches at any depth, a
/// pattern with a `/` is relative to the walked root. Users add to this list
/// (they cannot remove from it in 0.1).
pub const DEFAULT_IGNORES: &[&str] = &[
    ".git",
    ".cache",
    ".local/share/Trash",
    ".Trash",
    ".cargo/registry",
    ".rustup",
    ".npm",
    "node_modules",
    "target",
    "__pycache__",
];

/// The matcher for one root: the defaults plus the user's extra patterns.
/// Patterns that don't parse are returned so `doctor` can mention them.
pub fn build(root: &Path, extra: &[String]) -> (Gitignore, Vec<String>) {
    let mut builder = GitignoreBuilder::new(root);
    let mut bad = Vec::new();
    for pattern in DEFAULT_IGNORES
        .iter()
        .copied()
        .chain(extra.iter().map(String::as_str))
    {
        if builder.add_line(None, pattern).is_err() {
            bad.push(pattern.to_string());
        }
    }
    let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
    (matcher, bad)
}
