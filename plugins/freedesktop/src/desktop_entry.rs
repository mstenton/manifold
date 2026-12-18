//! A small reader for the freedesktop Desktop Entry format: just the
//! `[Desktop Entry]` and `[Desktop Action …]` groups, and just the parts
//! Manifold uses. Not a general INI parser.

use std::collections::HashMap;

/// The keys of one group, exactly as written (`Name[de]` is its own key).
#[derive(Debug, Default, Clone)]
pub struct Group(HashMap<String, String>);

impl Group {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn bool(&self, key: &str) -> bool {
        self.get(key) == Some("true")
    }

    /// A `;`-separated list value; `\;` is a literal semicolon.
    pub fn list(&self, key: &str) -> Vec<String> {
        let Some(value) = self.get(key) else {
            return Vec::new();
        };
        let mut items = vec![String::new()];
        let mut chars = value.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&';') => {
                    chars.next();
                    items.last_mut().unwrap().push(';');
                }
                ';' => items.push(String::new()),
                c => items.last_mut().unwrap().push(c),
            }
        }
        items.retain(|s| !s.is_empty());
        items
    }

    /// `key` in the best of `locales` (see `Env::locales`), else unlocalised.
    pub fn localized(&self, key: &str, locales: &[String]) -> Option<&str> {
        locales
            .iter()
            .find_map(|l| self.get(&format!("{key}[{l}]")))
            .or_else(|| self.get(key))
    }
}

#[derive(Debug, Default)]
pub struct DesktopFile {
    pub entry: Group,
    /// `[Desktop Action id]` groups by id.
    pub actions: HashMap<String, Group>,
}

/// Undo the format's value escapes: `\s \n \t \r \\`.
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            // `\;` is meaningful to list values, so keep it for them.
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

pub fn parse(text: &str) -> DesktopFile {
    enum Section {
        Entry,
        Action(String),
        Other,
    }
    let mut file = DesktopFile::default();
    let mut section = Section::Other;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = if name == "Desktop Entry" {
                Section::Entry
            } else if let Some(id) = name.strip_prefix("Desktop Action ") {
                Section::Action(id.trim().to_string())
            } else {
                Section::Other
            };
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let group = match &section {
            Section::Entry => &mut file.entry,
            Section::Action(id) => file.actions.entry(id.clone()).or_default(),
            Section::Other => continue,
        };
        // The first occurrence of a key wins.
        group
            .0
            .entry(key.trim().to_string())
            .or_insert_with(|| unescape(value.trim_start()));
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# a comment
[Desktop Entry]
Type=Application
Name=Files
Name[de]=Dateien
Name[de_AT]=Dateien AT
Comment=Browse\\sthe\\sfile\\ssystem
Actions=window;second\\;one;
OnlyShowIn=GNOME;KDE;
Name=ignored duplicate

[Desktop Action window]
Name=New window
Exec=files --new-window

[Something Else]
Name=not ours
";

    #[test]
    fn parses_groups_and_keeps_the_first_duplicate() {
        let f = parse(SAMPLE);
        assert_eq!(f.entry.get("Name"), Some("Files"));
        assert_eq!(f.entry.get("Comment"), Some("Browse the file system"));
        assert_eq!(f.actions["window"].get("Exec"), Some("files --new-window"));
        assert!(!f.actions.contains_key("Something Else"));
    }

    #[test]
    fn localised_keys_prefer_the_most_specific_locale() {
        let f = parse(SAMPLE);
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            f.entry.localized("Name", &l(&["de_AT", "de"])),
            Some("Dateien AT")
        );
        assert_eq!(f.entry.localized("Name", &l(&["de"])), Some("Dateien"));
        assert_eq!(f.entry.localized("Name", &l(&["fr"])), Some("Files"));
        assert_eq!(f.entry.localized("Name", &[]), Some("Files"));
    }

    #[test]
    fn lists_split_on_semicolons_and_honour_escapes() {
        let f = parse(SAMPLE);
        assert_eq!(f.entry.list("Actions"), ["window", "second;one"]);
        assert_eq!(f.entry.list("OnlyShowIn"), ["GNOME", "KDE"]);
        assert!(f.entry.list("Missing").is_empty());
    }
}
