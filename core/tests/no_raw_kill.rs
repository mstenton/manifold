//! Every signal sent to a process or a group goes through `manifold_core::signal`,
//! which refuses pid 0 and 1 (`kill(-1)` ends a login session). A raw `libc::kill`
//! anywhere else skips that guard, so this test reads every Rust source in the
//! workspace and fails on one.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != ".git" {
                sources(&path, found);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn no_signal_is_sent_except_through_the_guarded_helpers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The helper itself, and this file (which talks about what it looks for).
    let allowed = [
        here.join("src/signal.rs"),
        here.join("tests/no_raw_kill.rs"),
    ];
    let needles = ["libc::kill", "libc::killpg"];
    let mut files = Vec::new();
    sources(root, &mut files);
    assert!(files.len() > 20, "found only {} sources", files.len());
    let mut offenders = Vec::new();
    for file in files.iter().filter(|f| !allowed.contains(f)) {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for (n, line) in text.lines().enumerate() {
            if needles.iter().any(|needle| line.contains(needle)) {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "use manifold_core::signal::{{kill_process, kill_group}} instead:\n{}",
        offenders.join("\n")
    );
}
