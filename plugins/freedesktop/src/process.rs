//! Carrying out actions that run a command (an app, or a configured action):
//! start a process, fully detached.
//!
//! The process gets its own session and no stdio, so closing the frontend (or
//! the terminal the daemon was first started from) never kills it. It inherits
//! the daemon's environment and starts in the user's home directory. We reap
//! it from a small thread so finished apps don't linger as zombies.

use crate::env::Env;
use crate::terminal::{self, Terminal};
use manifold_core::protocol::Check;
use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::commands;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub struct Process {
    env: Env,
    terminal: Option<Terminal>,
    notes: Vec<String>,
    cwd: Option<PathBuf>,
}

impl Process {
    pub fn new(env: Env, configured_terminal: Option<&str>) -> Self {
        let choice = terminal::choose(configured_terminal, &env);
        Process {
            cwd: env.home.clone(),
            env,
            terminal: choice.terminal,
            notes: choice.notes,
        }
    }
}

impl Integrator for Process {
    fn name(&self) -> &str {
        "process"
    }

    /// Only for actions that have a command (see `commands::command_for`), and only if a
    /// terminal exists when the app needs one.
    fn can_run(&self, item: &Item, action: &Action) -> bool {
        commands::command_for(item, action).is_some_and(|c| !c.terminal || self.terminal.is_some())
    }

    fn run(&self, item: &Item, action: &Action, context: &Context) -> Result<Outcome, String> {
        let command = commands::command_for(item, action)
            .ok_or_else(|| format!("'{}' has no command to run", action.id))?;
        let argv = if command.terminal {
            let terminal = self
                .terminal
                .as_ref()
                .ok_or("this app needs a terminal and none was found")?;
            terminal.wrap(&command.argv)
        } else {
            command.argv
        };
        spawn_detached(&self.env, &argv, self.cwd.as_deref(), context)?;
        Ok(Outcome::Done)
    }

    fn diagnose(&self) -> Vec<Check> {
        let mut note = self.notes.join("; ");
        if !note.is_empty() {
            note.insert_str(0, " (");
            note.push(')');
        }
        vec![match &self.terminal {
            Some(t) => Check::ok(
                "terminal",
                format!("{} (from {}){note}", t.program.display(), t.source),
            ),
            None => Check::missing(
                "terminal",
                format!(
                    "none found; looked for the config setting, $TERMINAL, xdg-terminal-exec, then {}{note}",
                    terminal::FALLBACKS.join(", ")
                ),
                "apps that need a terminal (Terminal=true) cannot be launched",
            ),
        }]
    }
}

/// Start `argv` detached. With a client `context`, the program runs in the
/// client's environment (and is looked up on the client's `PATH`) and in the
/// client's directory when it exists; what the context lacks falls back to the
/// daemon's own (`env`, `cwd`).
pub(crate) fn spawn_detached(
    env: &Env,
    argv: &[String],
    cwd: Option<&std::path::Path>,
    context: &Context,
) -> Result<(), String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let lookup = match context.var("PATH") {
        Some(path) => Env {
            path: Some(path.into()),
            ..env.clone()
        },
        None => env.clone(),
    };
    let resolved = lookup
        .which(program)
        .ok_or_else(|| format!("command not found: {program}"))?;
    let mut command = Command::new(resolved);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(vars) = &context.env {
        command.env_clear().envs(vars);
    }
    let client_dir = context.cwd.as_deref().map(std::path::Path::new);
    if let Some(dir) = client_dir
        .filter(|d| d.is_dir())
        .or(cwd.filter(|d| d.is_dir()))
    {
        command.current_dir(dir);
    }
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        command.pre_exec(|| {
            // Without its own session there is no group to stop later, and a
            // close of the daemon's session would reach it: refuse to start it.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
