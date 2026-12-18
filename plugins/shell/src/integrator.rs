//! Carries out `run` and `terminal` on a command item: starts the line under
//! the shell, detached, and records the invocation.

use crate::spawn;
use crate::store::Store;
use manifold_core::protocol::Check;
use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::commands::{self as cmd, ACTION_RUN, ACTION_TERMINAL};
use std::sync::Arc;

/// Wraps a command in a terminal emulator; see the freedesktop plugin's
/// `terminal_wrapper`, which the binary passes in.
pub type TerminalWrap = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

pub struct Shell {
    store: Arc<Store>,
    /// The shell and the flag that makes it run a line: `sh -c`.
    shell: Vec<String>,
    terminal: Option<TerminalWrap>,
}

impl Shell {
    pub fn new(store: Arc<Store>, shell: Vec<String>, terminal: Option<TerminalWrap>) -> Self {
        Shell {
            store,
            shell,
            terminal,
        }
    }

    fn shell_argv(&self, line: &str) -> Vec<String> {
        let mut argv = self.shell.clone();
        argv.push(line.into());
        argv
    }

    fn shell_found(&self) -> bool {
        self.shell
            .first()
            .is_some_and(|s| spawn::which(s, &spawn::path_for(&Context::default())).is_some())
    }
}

impl Integrator for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    fn can_run(&self, item: &Item, action: &Action) -> bool {
        cmd::command_line(item).is_some()
            && match action.id.as_str() {
                ACTION_RUN => true,
                ACTION_TERMINAL => self.terminal.is_some(),
                _ => false,
            }
    }

    fn run(&self, item: &Item, action: &Action, context: &Context) -> Result<Outcome, String> {
        let line = cmd::command_line(item).ok_or("this item has no command line")?;
        let argv = match action.id.as_str() {
            ACTION_RUN => self.shell_argv(line),
            ACTION_TERMINAL => {
                let wrap = self.terminal.as_ref().ok_or("no terminal was found")?;
                wrap(&self.shell_argv(line))
            }
            other => return Err(format!("the shell cannot '{other}'")),
        };
        let mut child = spawn::detached(&argv, context)?;
        let id = self.store.start(line, &action.id, child.id());
        let store = Arc::clone(&self.store);
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                store.finish(&id, status);
            }
        });
        Ok(Outcome::Done)
    }

    fn diagnose(&self) -> Vec<Check> {
        let shell = self.shell.join(" ");
        let mut checks = vec![if self.shell_found() {
            Check::ok("shell", format!("{shell} (commands run under it)"))
        } else {
            Check::missing(
                "shell",
                format!("'{shell}' not found on PATH"),
                "commands cannot be run",
            )
        }];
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
