//! `mimeapps.list`: which app the user chose for a type, which they added, and
//! which they took away (the freedesktop "default applications" spec).
//!
//! Read from the config directories (`$XDG_CONFIG_HOME`, then
//! `$XDG_CONFIG_DIRS`) and, as the spec still allows, the `applications`
//! directories under the data dirs. An earlier file's choices come first.

use crate::env::Env;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Default)]
pub struct MimeApps {
    /// The user's chosen apps for a type, best first.
    pub default: HashMap<String, Vec<String>>,
    /// Apps added as able to open a type.
    pub added: HashMap<String, Vec<String>>,
    /// Apps taken off a type, whatever else says they can open it.
    pub removed: HashMap<String, HashSet<String>>,
    /// The files that existed and were read.
    pub read: Vec<PathBuf>,
}

impl MimeApps {
    pub fn load(env: &Env) -> MimeApps {
        let mut out = MimeApps::default();
        let places = env.config_dirs().into_iter().chain(env.application_dirs());
        for dir in places {
            let path = dir.join("mimeapps.list");
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.add(&text);
                out.read.push(path);
            }
        }
        out
    }

    fn add(&mut self, text: &str) {
        let mut section = "";
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name;
                continue;
            }
            let Some((mime, apps)) = line.split_once('=') else {
                continue;
            };
            let apps = apps.split(';').filter(|a| !a.is_empty()).map(String::from);
            match section {
                "Default Applications" => {
                    push_all(self.default.entry(mime.into()).or_default(), apps)
                }
                "Added Associations" => push_all(self.added.entry(mime.into()).or_default(), apps),
                "Removed Associations" => self.removed.entry(mime.into()).or_default().extend(apps),
                _ => {}
            }
        }
    }
}

fn push_all(list: &mut Vec<String>, apps: impl Iterator<Item = String>) {
    for app in apps {
        if !list.contains(&app) {
            list.push(app);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_sections_are_read_and_a_later_file_adds_after_an_earlier_one() {
        let mut m = MimeApps::default();
        m.add(
            "# comment\n[Default Applications]\ntext/plain=a.desktop;b.desktop;\n\
             [Added Associations]\ntext/plain=c.desktop;\n\
             [Removed Associations]\ntext/plain=d.desktop;\nimage/png=e.desktop;\n\
             [Other]\nx=y\n",
        );
        m.add("[Default Applications]\ntext/plain=b.desktop;z.desktop;\n");
        assert_eq!(
            m.default["text/plain"],
            ["a.desktop", "b.desktop", "z.desktop"]
        );
        assert_eq!(m.added["text/plain"], ["c.desktop"]);
        assert!(m.removed["text/plain"].contains("d.desktop"));
        assert!(m.removed["image/png"].contains("e.desktop"));
        assert_eq!(m.default.len(), 1, "an unknown section is ignored");
    }

    #[test]
    fn files_are_read_from_the_config_dirs_then_the_data_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (config, data) = (dir.path().join("config"), dir.path().join("data"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(data.join("applications")).unwrap();
        std::fs::write(
            config.join("mimeapps.list"),
            "[Default Applications]\nt/x=first.desktop\n",
        )
        .unwrap();
        std::fs::write(
            data.join("applications/mimeapps.list"),
            "[Default Applications]\nt/x=second.desktop\n",
        )
        .unwrap();
        let env = Env {
            xdg_config_home: Some(config.display().to_string()),
            xdg_config_dirs: Some("/nonexistent".into()),
            xdg_data_home: Some(data.display().to_string()),
            xdg_data_dirs: Some("/nonexistent".into()),
            ..Env::default()
        };
        let m = MimeApps::load(&env);
        assert_eq!(m.default["t/x"], ["first.desktop", "second.desktop"]);
        assert_eq!(m.read.len(), 2);
    }
}
