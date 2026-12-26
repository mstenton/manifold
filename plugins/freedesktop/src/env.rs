//! The slice of the process environment this plugin reads. The binary builds
//! one from the real environment and passes it in; tests build their own, so
//! nothing here depends on the machine it runs on.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: Option<PathBuf>,
    pub xdg_data_home: Option<String>,
    pub xdg_data_dirs: Option<String>,
    pub xdg_config_home: Option<String>,
    pub xdg_config_dirs: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub path: Option<String>,
    pub terminal: Option<String>,
    pub language: Option<String>,
    pub lc_all: Option<String>,
    pub lc_messages: Option<String>,
    pub lang: Option<String>,
}

impl Env {
    pub fn from_process() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Env {
            home: var("HOME").map(PathBuf::from),
            xdg_data_home: var("XDG_DATA_HOME"),
            xdg_data_dirs: var("XDG_DATA_DIRS"),
            xdg_config_home: var("XDG_CONFIG_HOME"),
            xdg_config_dirs: var("XDG_CONFIG_DIRS"),
            xdg_current_desktop: var("XDG_CURRENT_DESKTOP"),
            path: var("PATH"),
            terminal: var("TERMINAL"),
            language: var("LANGUAGE"),
            lc_all: var("LC_ALL"),
            lc_messages: var("LC_MESSAGES"),
            lang: var("LANG"),
        }
    }

    /// `$XDG_DATA_HOME` (default `~/.local/share`) then `$XDG_DATA_DIRS`
    /// (default `/usr/local/share:/usr/share`). Relative entries are ignored,
    /// as the spec says.
    pub fn data_dirs(&self) -> Vec<PathBuf> {
        let home_dir = self
            .xdg_data_home
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| self.home.as_ref().map(|h| h.join(".local/share")));
        let others = self
            .xdg_data_dirs
            .as_deref()
            .unwrap_or("/usr/local/share:/usr/share");
        home_dir
            .into_iter()
            .chain(others.split(':').map(PathBuf::from))
            .filter(|p| p.is_absolute())
            .collect()
    }

    /// `$XDG_CONFIG_HOME` (default `~/.config`) then `$XDG_CONFIG_DIRS`
    /// (default `/etc/xdg`); relative entries are ignored.
    pub fn config_dirs(&self) -> Vec<PathBuf> {
        let home_dir = self
            .xdg_config_home
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| self.home.as_ref().map(|h| h.join(".config")));
        let others = self.xdg_config_dirs.as_deref().unwrap_or("/etc/xdg");
        home_dir
            .into_iter()
            .chain(others.split(':').map(PathBuf::from))
            .filter(|p| p.is_absolute())
            .collect()
    }

    /// Where desktop entries live, in priority order.
    pub fn application_dirs(&self) -> Vec<PathBuf> {
        self.data_dirs()
            .into_iter()
            .map(|d| d.join("applications"))
            .collect()
    }

    /// `$XDG_CURRENT_DESKTOP`, split on colons.
    pub fn desktops(&self) -> Vec<String> {
        self.xdg_current_desktop
            .as_deref()
            .map(|d| {
                d.split(':')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn path_dirs(&self) -> Vec<PathBuf> {
        self.path
            .as_deref()
            .map(|p| std::env::split_paths(p).collect())
            .unwrap_or_default()
    }

    /// Locale names to try for localised keys, best first: for each language
    /// in `$LANGUAGE` (or the message locale), `lang_COUNTRY@MODIFIER`,
    /// `lang_COUNTRY`, `lang@MODIFIER`, `lang`. Empty for the C locale.
    pub fn locales(&self) -> Vec<String> {
        let messages = [&self.lc_all, &self.lc_messages, &self.lang]
            .into_iter()
            .flatten()
            .find(|v| !v.is_empty())
            .cloned();
        let Some(messages) = messages else {
            return Vec::new();
        };
        if messages == "C" || messages == "POSIX" {
            return Vec::new();
        }
        let wanted: Vec<String> = match self.language.as_deref() {
            Some(list) if !list.is_empty() => list.split(':').map(String::from).collect(),
            _ => vec![messages],
        };
        let mut out: Vec<String> = Vec::new();
        for locale in wanted {
            // lang_COUNTRY.ENCODING@MODIFIER: the modifier is last, so split
            // it off before dropping the encoding.
            let (rest, modifier) = match locale.split_once('@') {
                Some((r, m)) => (r, Some(m)),
                None => (locale.as_str(), None),
            };
            let rest = rest.split('.').next().unwrap_or("");
            let (lang, country) = match rest.split_once('_') {
                Some((l, c)) => (l, Some(c)),
                None => (rest, None),
            };
            if lang.is_empty() || lang == "C" || lang == "POSIX" {
                continue;
            }
            let mut push = |s: String| {
                if !out.contains(&s) {
                    out.push(s);
                }
            };
            if let (Some(c), Some(m)) = (country, modifier) {
                push(format!("{lang}_{c}@{m}"));
            }
            if let Some(c) = country {
                push(format!("{lang}_{c}"));
            }
            if let Some(m) = modifier {
                push(format!("{lang}@{m}"));
            }
            push(lang.to_string());
        }
        out
    }

    /// Find `program` the way a shell would, as an absolute path: a name with
    /// a slash is used as given (a relative one is taken relative to the
    /// daemon's directory, the only one known when deciding what to offer),
    /// otherwise it is the first executable file in `$PATH`.
    pub fn which(&self, program: &str) -> Option<PathBuf> {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        self.which_in(program, &base)
    }

    /// Like [`which`](Self::which), with a relative program (or `PATH` entry)
    /// taken relative to `base`: the directory the program will run in.
    pub fn which_in(&self, program: &str, base: &Path) -> Option<PathBuf> {
        if program.contains('/') {
            let p = base.join(program);
            return is_executable(&p).then_some(p);
        }
        self.path_dirs()
            .into_iter()
            .map(|d| base.join(d).join(program))
            .find(|p| is_executable(p))
    }
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dirs_follow_the_spec_order_and_defaults() {
        let env = Env {
            home: Some("/home/u".into()),
            ..Default::default()
        };
        let dirs: Vec<_> = env
            .data_dirs()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(
            dirs,
            ["/home/u/.local/share", "/usr/local/share", "/usr/share"]
        );
        let env = Env {
            xdg_data_home: Some("/h".into()),
            xdg_data_dirs: Some("/a:relative:/b".into()),
            ..Default::default()
        };
        let dirs: Vec<_> = env
            .data_dirs()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert_eq!(dirs, ["/h", "/a", "/b"]);
    }

    #[test]
    fn locales_expand_most_specific_first() {
        let env = Env {
            lang: Some("sr_RS.UTF-8@latin".into()),
            ..Default::default()
        };
        assert_eq!(env.locales(), ["sr_RS@latin", "sr_RS", "sr@latin", "sr"]);
        let env = Env {
            lang: Some("en_GB.UTF-8".into()),
            language: Some("de:en_GB".into()),
            ..Default::default()
        };
        assert_eq!(env.locales(), ["de", "en_GB", "en"]);
        let env = Env {
            lang: Some("C".into()),
            ..Default::default()
        };
        assert!(env.locales().is_empty());
    }

    #[test]
    fn desktops_split_on_colons() {
        let env = Env {
            xdg_current_desktop: Some("ubuntu:GNOME".into()),
            ..Default::default()
        };
        assert_eq!(env.desktops(), ["ubuntu", "GNOME"]);
    }
}
