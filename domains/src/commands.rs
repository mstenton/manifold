//! The commands domain, and actions that run a command.
//!
//! *The domain.* A shell command line you can run, and the runs that came of
//! it. Item types:
//! - `command`: a command line, arguments included, in the `command`
//!   property. Its id is `command:<line>`, so the same line is always the same
//!   item (typed once, remembered, rerun).
//! - `invocation`: one run of a command, brought into being by the action that
//!   started it (no provider discovered it). Properties: `command`, `state`
//!   (`running`, `exited`, `failed`, `stopped`), `exit_code`, `pid`, `started`
//!   and `ended` (seconds since the epoch).
//! - `prompt`: the place a prefix points at (`commands:prompt`); a query scoped
//!   to it means "the text is a command line".
//!
//! Actions on a command: `run` (fire and forget, the default) and `terminal`
//! (run it in a terminal). Who carries them out is not this crate's business.
//!
//! *What an action runs.*
//!
//! Two things carry a command. An action may bring its own, in the `argv`
//! parameter (a configured action, with the item's details already filled
//! in). Otherwise the item's domain says: an app's `launch` runs the app's
//! `argv` property. Whoever runs commands asks [`command_for`] and never
//! looks at parameters or properties itself.

use crate::apps;
use manifold_core::{Action, Adapter, Item};
use serde_json::Value;

pub use crate::apps::Command;

pub const DOMAIN: &str = "commands";
pub const TYPE_COMMAND: &str = "command";
pub const TYPE_INVOCATION: &str = "invocation";
pub const TYPE_PROMPT: &str = "prompt";

/// The item a prefix is scoped to.
pub const PROMPT_ID: &str = "commands:prompt";
/// The prefix's stable name (what `settings.prefixes` rebinds) and its default text.
pub const PREFIX_NAME: &str = "commands";
pub const PREFIX_DEFAULT: &str = ">";

pub const ACTION_RUN: &str = "run";
pub const ACTION_TERMINAL: &str = "terminal";

/// A command line longer than this (bytes) is refused.
pub const MAX_LINE: usize = 4096;

pub mod prop {
    pub const COMMAND: &str = "command";
    pub const STATE: &str = "state";
    pub const EXIT_CODE: &str = "exit_code";
    pub const PID: &str = "pid";
    pub const STARTED: &str = "started";
    pub const ENDED: &str = "ended";
}

pub mod state {
    pub const RUNNING: &str = "running";
    pub const EXITED: &str = "exited";
    pub const FAILED: &str = "failed";
    pub const STOPPED: &str = "stopped";
}

const ID_PREFIX: &str = "command:";

/// The id of the command item for `line`.
pub fn command_id(line: &str) -> String {
    format!("{ID_PREFIX}{line}")
}

/// The command line an id stands for, if it is a usable one: not blank, not
/// longer than [`MAX_LINE`], no NUL.
pub fn line_of_id(id: &str) -> Option<&str> {
    let line = id.strip_prefix(ID_PREFIX)?;
    (!line.trim().is_empty() && line.len() <= MAX_LINE && !line.contains('\0')).then_some(line)
}

/// The command item for `line` (the only place its layout is written).
pub fn command_item(line: &str) -> Item {
    let mut item = Item::new(command_id(line), DOMAIN, TYPE_COMMAND, line);
    item.properties
        .insert(prop::COMMAND.into(), Value::String(line.into()));
    item
}

/// The command line of a `command` item.
pub fn command_line(item: &Item) -> Option<&str> {
    if item.domain != DOMAIN || item.kind != TYPE_COMMAND {
        return None;
    }
    item.properties
        .get(prop::COMMAND)
        .and_then(Value::as_str)
        .filter(|l| !l.trim().is_empty() && l.len() <= MAX_LINE)
}

/// Offers `run` (the default) and `terminal` on command items.
pub struct CommandsAdapter;

impl Adapter for CommandsAdapter {
    fn name(&self) -> &str {
        "commands"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        if command_line(item).is_none() {
            return Vec::new();
        }
        vec![
            Action::new(ACTION_RUN, "Run").as_default(),
            Action::new(ACTION_TERMINAL, "Run in a terminal"),
        ]
    }
}

/// The parameter holding a command: a list of strings, program first.
pub const PARAM_ARGV: &str = "argv";

/// The command for `action` on `item`, if there is one. An action's own
/// `argv` wins over what the domain would do, so a configured action can
/// replace a built-in one with the same id.
pub fn command_for(item: &Item, action: &Action) -> Option<Command> {
    if let Some(argv) = action.list_param(PARAM_ARGV) {
        return (!argv.is_empty()).then(|| Command {
            argv: argv.to_vec(),
            terminal: false,
        });
    }
    apps::command_for(item, action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifold_core::Param;
    use serde_json::json;

    #[test]
    fn a_command_item_round_trips_through_its_id_and_offers_run_then_terminal() {
        let item = command_item("df -h");
        assert_eq!(item.id, "command:df -h");
        assert_eq!(line_of_id(&item.id), Some("df -h"));
        assert_eq!(command_line(&item), Some("df -h"));
        let ids: Vec<_> = CommandsAdapter
            .actions(&item)
            .into_iter()
            .map(|a| (a.id, a.default))
            .collect();
        assert_eq!(ids, [("run".into(), true), ("terminal".into(), false)]);
    }

    #[test]
    fn blank_overlong_or_nul_lines_are_not_commands() {
        for bad in ["command:", "command:   ", "command:a\0b", "other:ls"] {
            assert_eq!(line_of_id(bad), None, "{bad:?}");
        }
        let long = format!("command:{}", "x".repeat(MAX_LINE + 1));
        assert_eq!(line_of_id(&long), None);
        let mut item = Item::new("x", DOMAIN, TYPE_PROMPT, "x");
        item.properties.insert("command".into(), json!("ls"));
        assert!(
            command_line(&item).is_none(),
            "only command items have a line"
        );
        assert!(CommandsAdapter.actions(&item).is_empty());
        // A leading space is part of the line (it decides history, later).
        assert_eq!(line_of_id("command: secret"), Some(" secret"));
    }

    fn app() -> Item {
        let mut item = Item::new("a", apps::DOMAIN, apps::TYPE_APP, "A");
        item.properties.insert("argv".into(), json!(["a-app"]));
        item
    }

    #[test]
    fn an_action_with_its_own_argv_runs_that() {
        let item = Item::new("n", "notes", "note", "N");
        let action = Action::new("edit", "Edit")
            .with_param(PARAM_ARGV, Param::List(vec!["nvim".into(), "/x".into()]));
        let command = command_for(&item, &action).unwrap();
        assert_eq!(command.argv, ["nvim", "/x"]);
        assert!(!command.terminal);
    }

    #[test]
    fn its_own_argv_replaces_the_domains_for_the_same_id() {
        let action = Action::new("launch", "Launch").with_param(
            PARAM_ARGV,
            Param::List(vec!["wrapper".into(), "a-app".into()]),
        );
        assert_eq!(command_for(&app(), &action).unwrap().argv[0], "wrapper");
        // No params: the app's own command, as before.
        let plain = Action::new("launch", "Launch");
        assert_eq!(command_for(&app(), &plain).unwrap().argv, ["a-app"]);
    }

    #[test]
    fn an_empty_or_wrongly_typed_argv_is_no_command() {
        let item = app();
        let empty = Action::new("x", "X").with_param(PARAM_ARGV, Param::List(vec![]));
        let text = Action::new("launch", "L").with_param(PARAM_ARGV, Param::Text("ls".into()));
        assert!(command_for(&item, &empty).is_none());
        // Text is not a list, so it is ignored and the domain decides.
        assert_eq!(command_for(&item, &text).unwrap().argv, ["a-app"]);
    }
}
