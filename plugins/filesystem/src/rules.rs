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
/// Patterns that don't parse are returned so `doctor` can mention them. If the
/// set as a whole cannot be built, the defaults still apply and every extra
/// pattern is returned as one that does nothing.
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
    match builder.build() {
        Ok(matcher) => (matcher, bad),
        Err(_) => (defaults_only(root), extra.to_vec()),
    }
}

/// The default ignores alone (what is left when the user's patterns break the set).
fn defaults_only(root: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(root);
    for pattern in DEFAULT_IGNORES {
        let _ = builder.add_line(None, pattern);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_alone_still_hide_what_they_hide() {
        let root = Path::new("/home/x");
        let matcher = defaults_only(root);
        assert!(
            matcher
                .matched(root.join("proj/node_modules"), true)
                .is_ignore()
        );
        assert!(matcher.matched(root.join(".git"), true).is_ignore());
        assert!(!matcher.matched(root.join("proj/src"), true).is_ignore());
    }

    #[test]
    fn a_pattern_that_does_not_parse_is_returned_and_the_defaults_stay() {
        let root = Path::new("/home/x");
        let (matcher, bad) = build(root, &["{a".to_string(), "keepout".to_string()]);
        assert_eq!(bad, ["{a"]);
        assert!(matcher.matched(root.join("node_modules"), true).is_ignore());
        assert!(matcher.matched(root.join("keepout"), true).is_ignore());
    }
}
