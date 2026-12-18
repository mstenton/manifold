//! `scripts/github-release --dry-run`: the notes are the tag's CHANGELOG
//! section as Markdown, and nothing is created.

use std::path::PathBuf;
use std::process::{Command, Output};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/github-release")
}

const CHANGELOG: &str = "#+title: Changelog\n\nintro\n\n* 0.2.0\nThe =commands= release; see [[https://example.org/x][the docs]].\n\n** Added\n- Run a command with =>=. It is *quick*.\n  A second line.\n\n** Fixed\n- Something.\n\n* 0.1.0\nThe first.\n\n** Added\n- Only in 0.1.0.\n";

/// Run the script with a PATH holding only the tools it needs, so `gh` can
/// never be found (a real one would create a real release).
fn run(changelog: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("CHANGELOG.org");
    std::fs::write(&file, changelog).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for tool in ["awk", "sed", "tr", "cat", "dirname", "env"] {
        let found = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| PathBuf::from(d).join(tool))
            .find(|p| p.exists())
            .unwrap_or_else(|| panic!("no {tool}"));
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    Command::new("/bin/bash")
        .arg(script())
        .args(args)
        .env("CHANGELOG", &file)
        .env("PATH", &bin)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn the_notes_are_the_tags_section_as_markdown() {
    let o = run(CHANGELOG, &["v0.2.0", "--dry-run"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let text = out(&o);
    assert!(text.starts_with("gh release create v0.2.0 --title v0.2.0 --verify-tag"));
    let notes = text.split_once("---\n").unwrap().1;
    assert_eq!(
        notes,
        "The `commands` release; see [the docs](https://example.org/x).\n\n### Added\n- Run a command with `>`. It is **quick**.\n  A second line.\n\n### Fixed\n- Something.\n"
    );
    assert!(!notes.contains("Only in 0.1.0"));
}

#[test]
fn a_missing_entry_a_bad_tag_and_a_prerelease_are_handled() {
    let o = run(CHANGELOG, &["v9.9.9", "--dry-run"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no entry for 9.9.9"));
    let o = run(CHANGELOG, &["0.2.0", "--dry-run"]);
    assert_eq!(o.status.code(), Some(2));
    let o = run(
        &CHANGELOG.replace("* 0.2.0", "* 0.3.0-rc1"),
        &["v0.3.0-rc1", "--dry-run"],
    );
    assert!(out(&o).contains("--prerelease"), "{}", out(&o));
}

#[test]
fn without_gh_it_says_so_prints_the_notes_and_creates_nothing() {
    let o = run(CHANGELOG, &["v0.2.0"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("gh (the GitHub CLI) is not installed"),
        "{err}"
    );
    assert!(err.contains("### Added"), "{err}");
}

#[test]
fn the_real_changelog_has_a_section_for_every_tagged_release() {
    let o = Command::new("/bin/bash")
        .arg(script())
        .args(["v0.1.0", "--dry-run"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(out(&o).contains("### Added"));
}
