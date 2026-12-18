//! Actions that run a command: one place that says what to run.
//!
//! Two things carry a command. An action may bring its own, in the `argv`
//! parameter (a configured action, with the item's details already filled
//! in). Otherwise the item's domain says: an app's `launch` runs the app's
//! `argv` property. Whoever runs commands asks [`command_for`] and never
//! looks at parameters or properties itself.

use crate::apps;
use manifold_core::{Action, Item};

pub use crate::apps::Command;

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
