//! The apps domain: things you can launch.
//!
//! An item of type `app` carries these properties:
//! - `argv`: the command to run, as a list of strings (no shell involved),
//! - `terminal`: true if it must run inside a terminal emulator,
//! - `extra_actions`: further things the app offers, each
//!   `{"id", "label", "argv"}` (for example "New window").
//!
//! The `launch` action runs `argv`; an extra action runs its own `argv`
//! (offered as `action:<id>`). Whoever carries the action out asks
//! [`command_for`] what to run and never inspects the properties itself.

use manifold_core::{Action, Adapter, Item};
use serde_json::{Value, json};

pub const DOMAIN: &str = "apps";
pub const TYPE_APP: &str = "app";

pub const ACTION_LAUNCH: &str = "launch";
/// Extra actions are offered as `action:<id>`, so they can never collide
/// with `launch`.
pub const EXTRA_ACTION_PREFIX: &str = "action:";

/// The relation from an app to the files it opens: the other direction of
/// `open-with` (see [`crate::files::RELATION_OPEN_WITH`]).
pub const RELATION_OPENS: &str = "opens";

pub mod prop {
    pub const ARGV: &str = "argv";
    pub const TERMINAL: &str = "terminal";
    pub const EXTRA_ACTIONS: &str = "extra_actions";
}

/// An app, as a provider describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: String,
    pub name: String,
    pub subtitle: Option<String>,
    pub icon: Option<String>,
    pub argv: Vec<String>,
    pub terminal: bool,
    pub extra_actions: Vec<ExtraAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraAction {
    pub id: String,
    pub label: String,
    pub argv: Vec<String>,
}

impl App {
    /// The item a client sees. The only place the property layout is written.
    pub fn into_item(self) -> Item {
        let mut item = Item::new(self.id, DOMAIN, TYPE_APP, self.name);
        item.subtitle = self.subtitle;
        item.icon = self.icon;
        item.properties.insert(prop::ARGV.into(), json!(self.argv));
        item.properties
            .insert(prop::TERMINAL.into(), json!(self.terminal));
        let extras: Vec<Value> = self
            .extra_actions
            .iter()
            .map(|a| json!({"id": a.id, "label": a.label, "argv": a.argv}))
            .collect();
        item.properties
            .insert(prop::EXTRA_ACTIONS.into(), json!(extras));
        item
    }
}

/// What carrying out an action means for an app: a command, and whether it
/// needs a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    pub terminal: bool,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn extras(item: &Item) -> Vec<ExtraAction> {
    let Some(list) = item
        .properties
        .get(prop::EXTRA_ACTIONS)
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            let argv = strings(e.get("argv"));
            Some(ExtraAction {
                id: e.get("id")?.as_str()?.to_string(),
                label: e.get("label")?.as_str()?.to_string(),
                argv: (!argv.is_empty()).then_some(argv)?,
            })
        })
        .collect()
}

/// The command for `action` on `item`, if this is an app action that has one.
pub fn command_for(item: &Item, action: &Action) -> Option<Command> {
    if item.domain != DOMAIN || item.kind != TYPE_APP {
        return None;
    }
    let argv = if action.id == ACTION_LAUNCH {
        strings(item.properties.get(prop::ARGV))
    } else {
        let wanted = action.id.strip_prefix(EXTRA_ACTION_PREFIX)?;
        extras(item).into_iter().find(|a| a.id == wanted)?.argv
    };
    if argv.is_empty() {
        return None;
    }
    let terminal = item
        .properties
        .get(prop::TERMINAL)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(Command { argv, terminal })
}

/// Offers `launch` (and the app's extra actions) for items of type `app`,
/// whoever provided them.
pub struct AppsAdapter;

impl Adapter for AppsAdapter {
    fn name(&self) -> &str {
        "apps"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        if item.domain != DOMAIN || item.kind != TYPE_APP {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if !strings(item.properties.get(prop::ARGV)).is_empty() {
            actions.push(Action::new(ACTION_LAUNCH, "Launch").as_default());
        }
        for extra in extras(item) {
            actions.push(Action::new(
                format!("{EXTRA_ACTION_PREFIX}{}", extra.id),
                extra.label,
            ));
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Item {
        App {
            id: "demo.desktop".into(),
            name: "Demo".into(),
            subtitle: None,
            icon: Some("demo".into()),
            argv: vec!["demo".into(), "--fast".into()],
            terminal: true,
            extra_actions: vec![ExtraAction {
                id: "new-window".into(),
                label: "New window".into(),
                argv: vec!["demo".into(), "--new".into()],
            }],
        }
        .into_item()
    }

    #[test]
    fn an_app_offers_launch_and_its_extra_actions() {
        let ids: Vec<_> = AppsAdapter
            .actions(&sample())
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, ["launch", "action:new-window"]);
    }

    #[test]
    fn actions_depend_on_what_the_item_is_not_who_made_it() {
        // Same type and properties built by hand, as a script might.
        let mut item = Item::new("x", DOMAIN, TYPE_APP, "X");
        item.properties.insert(prop::ARGV.into(), json!(["x"]));
        assert_eq!(AppsAdapter.actions(&item).len(), 1);
        // A different type gets nothing.
        item.kind = "file".into();
        assert!(AppsAdapter.actions(&item).is_empty());
    }

    #[test]
    fn no_argv_means_no_launch() {
        let mut item = Item::new("x", DOMAIN, TYPE_APP, "X");
        assert!(AppsAdapter.actions(&item).is_empty());
        item.properties.insert(prop::ARGV.into(), json!([]));
        assert!(AppsAdapter.actions(&item).is_empty());
    }

    #[test]
    fn command_for_resolves_each_action() {
        let item = sample();
        let launch = command_for(&item, &Action::new("launch", "")).unwrap();
        assert_eq!(launch.argv, ["demo", "--fast"]);
        assert!(launch.terminal);
        let extra = command_for(&item, &Action::new("action:new-window", "")).unwrap();
        assert_eq!(extra.argv, ["demo", "--new"]);
        assert!(command_for(&item, &Action::new("action:nope", "")).is_none());
        assert!(command_for(&item, &Action::new("open", "")).is_none());
    }
}
