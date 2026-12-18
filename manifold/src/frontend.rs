//! `manifold doctor` lines about the rofi frontend. The daemon can't see
//! these (rofi is not part of it), so the command-line client adds them.
//! A missing piece only removes the rofi frontend; everything else works.

use manifold_core::protocol::Check;
use std::path::{Path, PathBuf};

/// The plugin directories rofi is commonly built with. `ROFI_PLUGIN_PATH`
/// (a colon-separated list) comes first.
fn plugin_dirs(env_path: Option<&str>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env_path
        .into_iter()
        .flat_map(|p| p.split(':'))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect();
    dirs.extend(
        [
            "/usr/lib/rofi",
            "/usr/lib64/rofi",
            "/usr/lib/x86_64-linux-gnu/rofi",
            "/usr/lib/aarch64-linux-gnu/rofi",
            "/usr/local/lib/rofi",
        ]
        .map(PathBuf::from),
    );
    dirs.extend(home.map(|h| h.join(".local/lib/rofi")));
    dirs
}

fn on_path(program: &str, path: &str) -> Option<PathBuf> {
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(program))
        .find(|p| p.is_file())
}

pub fn checks() -> Vec<Check> {
    let path = std::env::var("PATH").unwrap_or_default();
    let plugin_path = std::env::var("ROFI_PLUGIN_PATH").ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    checks_in(&path, &plugin_dirs(plugin_path.as_deref(), home.as_deref()))
}

fn checks_in(path: &str, plugin_dirs: &[PathBuf]) -> Vec<Check> {
    let cost =
        "the rofi frontend (scripts/manifold-rofi) cannot open; the command line still works";
    let rofi = match on_path("rofi", path) {
        Some(p) => Check::ok("rofi", p.display().to_string()),
        None => Check::missing("rofi", "not found on PATH", cost),
    };
    let blocks = match plugin_dirs
        .iter()
        .map(|d| d.join("blocks.so"))
        .find(|p| p.is_file())
    {
        Some(p) => Check::ok("rofi-blocks", p.display().to_string()),
        None => Check::missing(
            "rofi-blocks",
            format!(
                "blocks.so not found in {} (set ROFI_PLUGIN_PATH if it is elsewhere)",
                plugin_dirs
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            cost,
        ),
    };
    vec![rofi, blocks]
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifold_core::protocol::CheckState;

    #[test]
    fn both_are_reported_missing_and_say_what_that_costs() {
        let dir = tempfile::tempdir().unwrap();
        let checks = checks_in(dir.path().to_str().unwrap(), &[dir.path().join("rofi")]);
        assert_eq!(checks.len(), 2);
        assert!(checks.iter().all(|c| c.state == CheckState::Missing));
        assert!(
            checks[0]
                .cost
                .as_ref()
                .unwrap()
                .contains("command line still works")
        );
        assert!(checks[1].detail.contains("ROFI_PLUGIN_PATH"));
    }

    #[test]
    fn they_are_found_where_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(dir.path().join("rofi"), "").unwrap();
        std::fs::write(plugins.join("blocks.so"), "").unwrap();
        let checks = checks_in(dir.path().to_str().unwrap(), &[plugins]);
        assert!(checks.iter().all(|c| c.state == CheckState::Ok));
        assert!(checks[1].detail.ends_with("blocks.so"));
    }

    #[test]
    fn rofis_plugin_path_comes_before_the_usual_places() {
        let dirs = plugin_dirs(Some("/opt/a:/opt/b"), Some(Path::new("/home/u")));
        assert_eq!(dirs[0], Path::new("/opt/a"));
        assert_eq!(dirs[1], Path::new("/opt/b"));
        assert!(dirs.contains(&PathBuf::from("/usr/lib/rofi")));
        assert_eq!(dirs.last().unwrap(), Path::new("/home/u/.local/lib/rofi"));
    }
}
