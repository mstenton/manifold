//! Carries out the commands domain's actions: starts a line under the shell,
//! detached, and records the invocation; stops and reruns invocations.

use crate::capture::Capture;
use crate::spawn;
use crate::stop;
use crate::store::Store;
use manifold_core::protocol::Check;
use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::commands::{
    self as cmd, ACTION_RERUN, ACTION_RUN, ACTION_SHOW, ACTION_STOP, ACTION_TERMINAL, prop, state,
};
use std::sync::Arc;

/// Wraps a command in a terminal emulator; see the freedesktop plugin's
/// `terminal_wrapper`, which the binary passes in.
pub type TerminalWrap = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

pub struct Shell {
    store: Arc<Store>,
    /// The shell and the flag that makes it run a line (`sh -c`), with the
    /// shell resolved *once*, from the daemon's `PATH`, to an absolute path. It
    /// is run by that path, whatever the client's `PATH` is; the command line
    /// inside it is looked up by the shell, in the client's environment. `None`
    /// when it was not found: then `run`, `show` and `terminal` are not offered.
    shell: Option<Vec<String>>,
    /// What the user (or the default) called the shell, for `doctor`.
    shell_name: String,
    terminal: Option<TerminalWrap>,
}

impl Shell {
    pub fn new(store: Arc<Store>, shell: Vec<String>, terminal: Option<TerminalWrap>) -> Self {
        let shell_name = shell.join(" ");
        // The daemon's PATH and directory: the only ones there are at load.
        let (path, _) = spawn::path_for(&Context::default());
        let base = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let resolved = shell.split_first().and_then(|(program, flags)| {
            let mut argv = vec![
                spawn::which(program, &path, &base)?
                    .to_string_lossy()
                    .into(),
            ];
            argv.extend(flags.iter().cloned());
            Some(argv)
        });
        Shell {
            store,
            shell: resolved,
            shell_name,
            terminal,
        }
    }

    /// The argv that runs `line` under the resolved shell.
    fn shell_argv(&self, line: &str) -> Result<Vec<String>, String> {
        let mut argv = self.shell.clone().ok_or_else(|| {
            format!(
                "the shell '{}' was not found on the daemon's PATH",
                self.shell_name
            )
        })?;
        argv.push(line.into());
        Ok(argv)
    }

    /// Start `line` the way action `via` says, record it, and return the id of
    /// the new invocation. Only `show` captures output.
    fn start(&self, line: &str, via: &str, context: &Context) -> Result<String, String> {
        let argv = match via {
            ACTION_RUN | ACTION_SHOW => self.shell_argv(line)?,
            ACTION_TERMINAL => {
                let wrap = self.terminal.as_ref().ok_or("no terminal was found")?;
                wrap(&self.shell_argv(line)?)
            }
            other => return Err(format!("the shell cannot '{other}'")),
        };
        let (mut child, capture): (_, Option<Arc<Capture>>) = if via == ACTION_SHOW {
            let (child, capture) = spawn::capturing(&argv, context)?;
            (child, Some(capture))
        } else {
            (spawn::detached(&argv, context)?, None)
        };
        let id = self.store.start(line, via, child.id(), capture);
        self.store.history().record(line);
        let (store, waiting_for) = (Arc::clone(&self.store), id.clone());
        std::thread::spawn(move || match child.wait() {
            Ok(status) => store.finish(&waiting_for, status),
            Err(e) => store.finish_unknown(&waiting_for, &e.to_string()),
        });
        Ok(id)
    }

    /// What starting with `via` leads to: look at the output, or nothing more.
    fn outcome(via: &str, id: String) -> Outcome {
        if via == ACTION_SHOW {
            Outcome::Browse(id)
        } else {
            Outcome::Done
        }
    }
}

impl Integrator for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    fn can_run(&self, item: &Item, action: &Action) -> bool {
        if cmd::command_line(item).is_some() {
            // Offered exactly when `start` can dispatch it: the same resolved
            // shell (and terminal) is what runs.
            return match action.id.as_str() {
                ACTION_RUN | ACTION_SHOW => self.shell.is_some(),
                ACTION_TERMINAL => self.shell.is_some() && self.terminal.is_some(),
                _ => false,
            };
        }
        match (cmd::state_of(item), action.id.as_str()) {
            (Some(_), ACTION_SHOW) => true,
            (Some(state::RUNNING), ACTION_STOP) => true,
            (Some(_), ACTION_STOP) => cmd::holds_output(item),
            (Some(s), ACTION_RERUN) if s != state::RUNNING => self.shell.is_some(),
            _ => false,
        }
    }

    fn run(&self, item: &Item, action: &Action, context: &Context) -> Result<Outcome, String> {
        if let Some(line) = cmd::command_line(item) {
            let id = self.start(line, &action.id, context)?;
            return Ok(Self::outcome(&action.id, id));
        }
        match action.id.as_str() {
            ACTION_SHOW => Ok(Outcome::Browse(item.id.clone())),
            ACTION_STOP => stop::stop(&self.store, &item.id).map(|()| Outcome::Done),
            ACTION_RERUN => {
                let run = self
                    .store
                    .get(&item.id)
                    .ok_or("that run is no longer remembered")?;
                let line = item
                    .properties
                    .get(prop::COMMAND)
                    .and_then(|c| c.as_str())
                    .unwrap_or(&run.line);
                let id = self.start(line, &run.via, context)?;
                Ok(Self::outcome(&run.via, id))
            }
            other => Err(format!("the shell cannot '{other}'")),
        }
    }

    fn diagnose(&self) -> Vec<Check> {
        let shell = &self.shell_name;
        let mut checks = vec![match &self.shell {
            Some(argv) => Check::ok(
                "shell",
                format!(
                    "{shell} (commands run under {}, found on the daemon's PATH)",
                    argv[0]
                ),
            ),
            None => Check::missing(
                "shell",
                format!("'{shell}' not found on the daemon's PATH"),
                "commands cannot be run (run, show and terminal are not offered)",
            ),
        }];
        let problems = self.store.problems();
        if !problems.is_empty() {
            checks.push(Check {
                name: "shell runs".into(),
                state: manifold_core::protocol::CheckState::Degraded,
                detail: format!(
                    "{} problem(s), latest: {}",
                    problems.len(),
                    problems.last().unwrap()
                ),
                cost: Some("a run may not have been stopped or its end not seen".into()),
            });
        }
        if self.terminal.is_none() {
            checks.push(Check::missing(
                "commands in a terminal",
                "no terminal found (see the terminal line)",
                "the 'run in a terminal' action is not offered",
            ));
        }
        checks
    }
}
