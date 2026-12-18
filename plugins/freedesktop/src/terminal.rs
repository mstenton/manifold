//! Choosing a terminal emulator for apps that need one (`Terminal=true`).
//!
//! Order: the configured terminal, then `$TERMINAL`, then `xdg-terminal-exec`,
//! then a short built-in list (below). The first one that exists wins; this is
//! never "whichever loaded first". If none exists, apps that need a terminal
//! lose their launch action and `manifold doctor` says why.

use crate::env::Env;
use std::path::PathBuf;

/// Tried last, in this order.
pub const FALLBACKS: &[&str] = &[
    "x-terminal-emulator",
    "kitty",
    "alacritty",
    "foot",
    "wezterm",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "xterm",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    pub program: PathBuf,
    /// Arguments that go between the program and the command to run.
    pub args: Vec<String>,
    /// Where it came from, for `doctor`: "config", "$TERMINAL", ...
    pub source: String,
}

impl Terminal {
    /// The full command line that runs `command` inside this terminal.
    pub fn wrap(&self, command: &[String]) -> Vec<String> {
        let mut argv = vec![self.program.display().to_string()];
        argv.extend(self.args.iter().cloned());
        argv.extend(command.iter().cloned());
        argv
    }
}

/// How each known terminal is told to run a command. Anything not listed
/// (a custom `$TERMINAL`) gets `-e`, which most terminals understand.
fn run_flag(program_name: &str) -> &'static [&'static str] {
    match program_name {
        "xdg-terminal-exec" | "kitty" | "foot" => &[],
        "wezterm" => &["start", "--"],
        "gnome-terminal" => &["--"],
        "xfce4-terminal" => &["-x"],
        _ => &["-e"],
    }
}

pub struct Choice {
    pub terminal: Option<Terminal>,
    /// Things worth telling the user, such as a configured terminal that
    /// does not exist.
    pub notes: Vec<String>,
}

/// `configured` is the user's setting: a program name or path, optionally
/// followed by extra arguments (`"kitty -1"`).
pub fn choose(configured: Option<&str>, env: &Env) -> Choice {
    let mut notes = Vec::new();
    let candidates = [
        ("config", configured),
        ("$TERMINAL", env.terminal.as_deref()),
        ("xdg-terminal-exec", Some("xdg-terminal-exec")),
    ];
    for (source, spec) in candidates {
        let Some(spec) = spec else { continue };
        match resolve(spec, source, env) {
            Some(t) => {
                return Choice {
                    terminal: Some(t),
                    notes,
                };
            }
            None if source != "xdg-terminal-exec" => {
                notes.push(format!("{source} is '{spec}', which was not found"));
            }
            None => {}
        }
    }
    for name in FALLBACKS {
        if let Some(t) = resolve(name, "built-in list", env) {
            return Choice {
                terminal: Some(t),
                notes,
            };
        }
    }
    Choice {
        terminal: None,
        notes,
    }
}

fn resolve(spec: &str, source: &str, env: &Env) -> Option<Terminal> {
    let mut words = spec.split_whitespace();
    let program = env.which(words.next()?)?;
    let name = program.file_name()?.to_string_lossy().to_string();
    let mut args: Vec<String> = words.map(String::from).collect();
    args.extend(run_flag(&name).iter().map(|s| s.to_string()));
    Some(Terminal {
        program,
        args,
        source: source.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// An environment whose PATH holds exactly the named fake programs.
    fn env_with(programs: &[&str]) -> (tempfile::TempDir, Env) {
        let dir = tempfile::tempdir().unwrap();
        for p in programs {
            let path = dir.path().join(p);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = Env {
            path: Some(dir.path().display().to_string()),
            ..Default::default()
        };
        (dir, env)
    }

    fn source(c: &Choice) -> &str {
        &c.terminal.as_ref().unwrap().source
    }

    #[test]
    fn config_beats_everything() {
        let (_d, mut env) = env_with(&["kitty", "foot", "xdg-terminal-exec"]);
        env.terminal = Some("foot".into());
        let c = choose(Some("kitty"), &env);
        assert_eq!(source(&c), "config");
        assert!(c.terminal.unwrap().program.ends_with("kitty"));
    }

    #[test]
    fn then_terminal_variable_then_xdg_terminal_exec_then_the_list() {
        let (_d, mut env) = env_with(&["foot", "xdg-terminal-exec", "xterm"]);
        env.terminal = Some("foot".into());
        assert_eq!(source(&choose(None, &env)), "$TERMINAL");
        env.terminal = None;
        assert_eq!(source(&choose(None, &env)), "xdg-terminal-exec");
        let (_d, env) = env_with(&["xterm", "alacritty"]);
        let c = choose(None, &env);
        assert_eq!(source(&c), "built-in list");
        // The list order decides: alacritty comes before xterm.
        assert!(c.terminal.unwrap().program.ends_with("alacritty"));
    }

    #[test]
    fn a_missing_configured_terminal_falls_through_and_is_noted() {
        let (_d, env) = env_with(&["xterm"]);
        let c = choose(Some("nonesuch"), &env);
        assert_eq!(source(&c), "built-in list");
        assert_eq!(c.notes, ["config is 'nonesuch', which was not found"]);
    }

    #[test]
    fn none_found_means_no_terminal() {
        let (_d, env) = env_with(&[]);
        assert!(choose(None, &env).terminal.is_none());
    }

    #[test]
    fn each_terminal_gets_its_own_run_flag() {
        let (_d, env) = env_with(&["alacritty", "kitty", "gnome-terminal", "mystery"]);
        let cmd = ["htop".to_string()];
        let wrap = |s: &str| choose(Some(s), &env).terminal.unwrap().wrap(&cmd);
        assert_eq!(&wrap("alacritty")[1..], ["-e", "htop"]);
        assert_eq!(&wrap("kitty")[1..], ["htop"]);
        assert_eq!(&wrap("gnome-terminal")[1..], ["--", "htop"]);
        assert_eq!(&wrap("mystery")[1..], ["-e", "htop"]);
        assert_eq!(&wrap("kitty -1")[1..], ["-1", "htop"]);
    }
}
