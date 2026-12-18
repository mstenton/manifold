//! The core does not know how it was configured. Nothing in its (non-test)
//! source names the configuration language or file; the binary and the Lua
//! crate may. What reaches clients says `configured`, not where from.

use std::path::Path;

/// The source before its first `#[cfg(test)]` (test data may name anything).
fn non_test(text: &str) -> &str {
    text.split("#[cfg(test)]").next().unwrap_or(text)
}

fn has_word(line: &str, word: &str) -> bool {
    let lower = line.to_lowercase();
    lower.match_indices(word).any(|(at, _)| {
        let before = lower[..at].chars().next_back();
        let after = lower[at + word.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

#[test]
fn core_names_neither_lua_nor_init_lua() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    let mut files = 0;
    for entry in std::fs::read_dir(&src).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        files += 1;
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in non_test(&text).lines().enumerate() {
            if has_word(line, "lua") || line.to_lowercase().contains("init.lua") {
                offenders.push(format!("{}:{}: {}", path.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(files >= 8, "found {files} sources");
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}

#[test]
fn the_word_finder_is_not_fooled_by_evaluate() {
    assert!(has_word("see `Lua` here", "lua") && has_word("init.lua", "lua"));
    assert!(!has_word("evaluate the value", "lua"));
}
