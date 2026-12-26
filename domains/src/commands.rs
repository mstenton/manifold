//! The commands domain, and actions that run a command.
//!
//! *The domain.* A shell command line you can run, and the runs that came of
//! it. Item types:
//! - `command`: a command line, arguments included, in the `command`
//!   property. Its id is `command:<line>`, so the same line is always the same
//!   item (typed once, remembered, rerun). A remembered one also has `last`
//!   (seconds since the epoch it last ran).
//! - `invocation`: one run of a command, brought into being by the action that
//!   started it (no provider discovered it). Properties: `command`, `state`
//!   (`running`, `exited`, `failed`, `stopped`), `exit_code`, `pid`, `started`
//!   and `ended` (seconds since the epoch).
//! - `prompt`: the place a prefix points at (`commands:prompt`); a query scoped
//!   to it means "the text is a command line".
//!
//! - `output-line`: a row of an invocation's output page (and its status row).
//!   Ids are `<invocation id>#status` and `<invocation id>#<n>`. The status row
//!   has `state`, `started` and `ended` like the invocation, and its label says
//!   only `running` while the run goes (no item's text holds a clock).
//!
//! Actions on a command: `run` (fire and forget, the default), `show` (run it
//! and show its output when it ends) and `terminal` (run it in a terminal).
//! On an invocation: `show` (its output page, the default), `stop` (while it
//! runs) and `rerun` (once it has ended). Who carries them out is not this
//! crate's business.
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
pub const TYPE_OUTPUT_LINE: &str = "output-line";

/// The item a prefix is scoped to.
pub const PROMPT_ID: &str = "commands:prompt";
/// The prefix's stable name (what `settings.prefixes` rebinds) and its default text.
pub const PREFIX_NAME: &str = "commands";
pub const PREFIX_DEFAULT: &str = ">";

pub const ACTION_RUN: &str = "run";
pub const ACTION_TERMINAL: &str = "terminal";
pub const ACTION_SHOW: &str = "show";
pub const ACTION_STOP: &str = "stop";
pub const ACTION_RERUN: &str = "rerun";

/// A command line longer than this (bytes) is refused.
pub const MAX_LINE: usize = 4096;

pub mod prop {
    pub const COMMAND: &str = "command";
    pub const STATE: &str = "state";
    pub const EXIT_CODE: &str = "exit_code";
    pub const PID: &str = "pid";
    pub const STARTED: &str = "started";
    pub const ENDED: &str = "ended";
    /// On a remembered command: when it was last run (seconds since the
    /// epoch). A client works out "3 min ago" from it with [`super::ago`]; an
    /// item never holds a clock in its text.
    pub const LAST: &str = "last";
    /// True on an ended run that still holds the pipe its output is read from
    /// (something it started is still running), so it can still be stopped.
    pub const HOLDS_OUTPUT: &str = "holds_output";
}

/// "3 min ago": how long ago something happened, for a client to show from a
/// number of seconds (items carry the time, never this text).
pub fn ago(secs: u64) -> String {
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

/// How long a run that is still going has been running, from its `started`
/// property: items hold no clock, so a client works the number out (an
/// invocation says "running", and so does a page's status row). `now` is
/// seconds since the epoch.
pub fn running_for(item: &Item, now: u64) -> Option<String> {
    let a_run =
        item.domain == DOMAIN && [TYPE_INVOCATION, TYPE_OUTPUT_LINE].contains(&item.kind.as_str());
    let running = item.properties.get(prop::STATE).and_then(|v| v.as_str()) == Some(state::RUNNING);
    let started = item
        .properties
        .get(prop::STARTED)
        .and_then(|v| v.as_u64())?;
    (a_run && running).then(|| format!("running for {} s", now.saturating_sub(started)))
}

/// What a client says after the label of a run or a remembered command, from
/// the clock: "running for 12 s" while a run goes, "run 3 min ago" for a
/// command with a `last`. `None` for anything else: the item's own text shows.
pub fn shown_note(item: &Item, now: u64) -> Option<String> {
    if item.kind == TYPE_INVOCATION
        && let Some(text) = running_for(item, now)
    {
        return Some(text);
    }
    if item.domain == DOMAIN
        && item.kind == TYPE_COMMAND
        && let Some(last) = item.properties.get(prop::LAST).and_then(|v| v.as_u64())
    {
        return Some(format!("run {}", ago(now.saturating_sub(last))));
    }
    None
}

/// An item's label as a client draws it: a page's status row reads "running
/// for 12 s" while its run goes. Any other label is the item's own.
pub fn shown_label(item: &Item, now: u64) -> String {
    if item.kind == TYPE_OUTPUT_LINE
        && let Some(text) = running_for(item, now)
    {
        return text;
    }
    item.label.clone()
}

/// Seconds since the epoch, for [`shown_note`] and [`shown_label`].
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether an ended run still holds its output pipe (see [`prop::HOLDS_OUTPUT`]).
pub fn holds_output(item: &Item) -> bool {
    item.properties
        .get(prop::HOLDS_OUTPUT)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub mod state {
    pub const RUNNING: &str = "running";
    pub const EXITED: &str = "exited";
    pub const FAILED: &str = "failed";
    pub const STOPPED: &str = "stopped";
}

const ID_PREFIX: &str = "command:";

/// The id of the command item for `line`.
/// Whether `id` is the id of a *private* command: one whose line starts with
/// a space (like a shell's `HISTCONTROL=ignorespace`). The id holds the whole
/// line, so anything that saves ids must leave these out; see
/// `Usage::ignoring`. Every private command that 0.2.0 wrote into
/// `usage.json` matches this too.
pub fn is_private_id(id: &str) -> bool {
    id.strip_prefix(ID_PREFIX)
        .is_some_and(|line| line.starts_with(' '))
}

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

/// The state of an invocation item, if it is one.
pub fn state_of(item: &Item) -> Option<&str> {
    if item.domain != DOMAIN || item.kind != TYPE_INVOCATION {
        return None;
    }
    item.properties.get(prop::STATE).and_then(Value::as_str)
}

/// Offers `run` (the default), `show` and `terminal` on command items, and
/// `show` (the default), `stop` and `rerun` on invocations (`stop` while one
/// runs, `rerun` once it has ended).
pub struct CommandsAdapter;

impl Adapter for CommandsAdapter {
    fn name(&self) -> &str {
        "commands"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        if command_line(item).is_some() {
            return vec![
                Action::new(ACTION_RUN, "Run").as_default(),
                Action::new(ACTION_SHOW, "Run and show output"),
                Action::new(ACTION_TERMINAL, "Run in a terminal"),
            ];
        }
        match state_of(item) {
            Some(state::RUNNING) => vec![
                // An invocation's id is transient: none of these is a use of it.
                Action::new(ACTION_SHOW, "Show output")
                    .as_default()
                    .not_a_use(),
                Action::new(ACTION_STOP, "Stop").not_a_use(),
            ],
            Some(_) => {
                let mut actions = vec![
                    Action::new(ACTION_SHOW, "Show output")
                        .as_default()
                        .not_a_use(),
                    Action::new(ACTION_RERUN, "Run again").not_a_use(),
                ];
                if holds_output(item) {
                    actions.push(Action::new(ACTION_STOP, "Stop what it left running").not_a_use());
                }
                actions
            }
            None => Vec::new(),
        }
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
    #[test]
    fn a_running_run_a_status_row_and_a_remembered_command_are_told_from_the_clock() {
        let mut run = Item::new("command:1", DOMAIN, TYPE_INVOCATION, "sleep 60");
        run.properties
            .insert(prop::STATE.into(), state::RUNNING.into());
        run.properties.insert(prop::STARTED.into(), 1_000.into());
        assert_eq!(
            running_for(&run, 1_012).as_deref(),
            Some("running for 12 s")
        );
        assert_eq!(shown_note(&run, 1_012).as_deref(), Some("running for 12 s"));
        assert_eq!(
            shown_label(&run, 1_012),
            "sleep 60",
            "an invocation keeps its label"
        );
        let mut status = Item::new("command:1:status", DOMAIN, TYPE_OUTPUT_LINE, "running");
        status.properties.extend(run.properties.clone());
        assert_eq!(shown_label(&status, 1_012), "running for 12 s");
        run.properties
            .insert(prop::STATE.into(), state::EXITED.into());
        assert_eq!(shown_note(&run, 1_012), None);
        let mut command = Item::new("command:x", DOMAIN, TYPE_COMMAND, "ls");
        command.properties.insert(prop::LAST.into(), 820.into());
        assert_eq!(
            shown_note(&command, 1_000).as_deref(),
            Some("run 3 min ago")
        );
        assert_eq!(shown_note(&Item::new("a", "apps", "app", "A"), 1_000), None);
    }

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
        assert_eq!(
            ids,
            [
                ("run".into(), true),
                ("show".into(), false),
                ("terminal".into(), false)
            ]
        );
    }

    #[test]
    fn an_invocation_offers_stop_while_it_runs_and_rerun_after() {
        let ids = |s: &str| {
            let mut item = Item::new("run:1", DOMAIN, TYPE_INVOCATION, "x");
            item.properties.insert(prop::STATE.into(), json!(s));
            item.properties.insert(prop::COMMAND.into(), json!("x"));
            CommandsAdapter
                .actions(&item)
                .into_iter()
                .map(|a| (a.id, a.default))
                .collect::<Vec<_>>()
        };
        let show = ("show".to_string(), true);
        assert_eq!(ids("running"), [show.clone(), ("stop".into(), false)]);
        for ended in ["exited", "failed", "stopped"] {
            assert_eq!(
                ids(ended),
                [show.clone(), ("rerun".into(), false)],
                "{ended}"
            );
        }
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
        assert!(is_private_id("command: secret") && is_private_id("command:  two"));
        assert!(!is_private_id("command:echo hi") && !is_private_id("command:a b"));
        assert!(!is_private_id("app: x.desktop") && !is_private_id("run:1-2"));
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
