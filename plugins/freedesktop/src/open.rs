//! Opening files and folders with whatever the system uses (`xdg-open` by
//! default). The command is chosen explicitly: the configured opener, then
//! `xdg-open`. If neither exists there is no `open` action and `doctor` says
//! why; nothing else is affected.

use crate::env::Env;
use crate::process::spawn_detached;
use manifold_core::protocol::Check;
use manifold_core::{Action, Context, Integrator, Item, Outcome};
use manifold_domains::files;
use std::path::PathBuf;

const DEFAULT_OPENER: &str = "xdg-open";

pub struct Open {
    env: Env,
    /// The program and any arguments that come before the path.
    command: Option<(PathBuf, Vec<String>)>,
    source: &'static str,
    note: Option<String>,
    cwd: Option<PathBuf>,
}

impl Open {
    /// `configured` is the user's setting: a command such as `gio open`.
    pub fn new(env: Env, configured: Option<&str>) -> Self {
        let mut note = None;
        let mut found = None;
        for (source, spec) in [("config", configured), ("default", Some(DEFAULT_OPENER))] {
            let Some(spec) = spec else { continue };
            let mut words = spec.split_whitespace();
            let Some(program) = words.next() else {
                continue;
            };
            match env.which(program) {
                Some(path) => {
                    found = Some((path, words.map(String::from).collect(), source));
                    break;
                }
                None if source == "config" => {
                    note = Some(format!("the configured opener '{spec}' was not found"));
                }
                None => {}
            }
        }
        let (command, source) = match found {
            Some((program, args, source)) => (Some((program, args)), source),
            None => (None, "none"),
        };
        Open {
            cwd: env.home.clone(),
            env,
            command,
            source,
            note,
        }
    }
}

impl Integrator for Open {
    fn name(&self) -> &str {
        "open"
    }

    fn can_run(&self, item: &Item, action: &Action) -> bool {
        self.command.is_some() && action.id == files::ACTION_OPEN && files::path_of(item).is_some()
    }

    fn run(&self, item: &Item, _: &Action, context: &Context) -> Result<Outcome, String> {
        let (program, args) = self.command.as_ref().ok_or("no opener is available")?;
        let path = files::path_of(item).ok_or("this item has no path")?;
        let mut argv = vec![program.display().to_string()];
        argv.extend(args.iter().cloned());
        argv.push(path.to_string());
        spawn_detached(&self.env, &argv, self.cwd.as_deref(), context)?;
        Ok(Outcome::Done)
    }

    fn diagnose(&self) -> Vec<Check> {
        let note = self
            .note
            .as_ref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        vec![match &self.command {
            Some((program, args)) => Check::ok(
                "file opener",
                format!(
                    "{}{} (from {}){note}",
                    program.display(),
                    args.iter().map(|a| format!(" {a}")).collect::<String>(),
                    self.source
                ),
            ),
            None => Check::missing(
                "file opener",
                format!("none found: looked for the config setting, then {DEFAULT_OPENER}{note}"),
                "files and folders cannot be opened (no 'open' action)",
            ),
        }]
    }
}
