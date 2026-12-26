//! The item and action model: all a client ever sees.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// A thing Manifold knows about (an app, a file, a folder).
///
/// `id` is an opaque string, unique across domains. `properties` is a free
/// JSON map that the core never reads; adapters and integrators do.
/// `actions` is filled in by the core from adapters and integrators, so a
/// provider leaves it empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub domain: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub properties: Map<String, Value>,
    /// Links to other items (see [`Relation`]). Only their names go to
    /// clients; `related` gives what they lead to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<Relation>,
    #[serde(default)]
    pub actions: Vec<Action>,
    /// On a row of a query's results: how many actions the row leaves out
    /// (`actions` holds only the default one). `item` gives the whole list.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_actions: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A named link from an item to other items.
///
/// *Stored*: the item knows its answer (one item, here its id in `target`).
/// *Queried*: `target` is `None`; the core asks whoever answers the name.
/// A client sees only the name: the two kinds look the same from outside
/// (`manifold related` says which is which). On the wire a relation is its
/// name, so the target is not repeated on every row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct Relation {
    pub name: String,
    pub target: Option<String>,
}

impl Relation {
    /// A relation the item itself answers: the id of the one item it leads to.
    pub fn stored(name: impl Into<String>, target: impl Into<String>) -> Self {
        Relation {
            name: name.into(),
            target: Some(target.into()),
        }
    }

    /// A relation someone else answers when asked.
    pub fn queried(name: impl Into<String>) -> Self {
        Relation {
            name: name.into(),
            target: None,
        }
    }
}

impl From<String> for Relation {
    fn from(name: String) -> Self {
        Relation::queried(name)
    }
}

impl From<Relation> for String {
    fn from(r: Relation) -> String {
        r.name
    }
}

impl Item {
    pub fn new(
        id: impl Into<String>,
        domain: impl Into<String>,
        kind: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Item {
            id: id.into(),
            domain: domain.into(),
            kind: kind.into(),
            label: label.into(),
            subtitle: None,
            icon: None,
            properties: Map::new(),
            relations: Vec::new(),
            actions: Vec::new(),
            more_actions: 0,
        }
    }

    /// This item as a row of a list: its default action and a count of the
    /// others. A list of 200 rows is sent on every keystroke, and what an
    /// item can do besides its default is asked for when someone looks
    /// (`item`). An item with no default action keeps none and counts all.
    pub fn into_row(mut self) -> Item {
        let total = self.actions.len();
        self.actions.retain(|a| a.default);
        self.actions.truncate(1);
        self.more_actions = (total - self.actions.len()) as u32;
        self
    }

    /// Whether `other` says the same thing as this item: everything a provider
    /// supplies (id, domain, type, label, subtitle, icon, properties). Actions are
    /// not compared: the core adds them, so they follow from the rest. The core
    /// uses this to tell that an item's value changed while its id stayed.
    pub fn same_value(&self, other: &Item) -> bool {
        self.id == other.id
            && self.domain == other.domain
            && self.kind == other.kind
            && self.label == other.label
            && self.subtitle == other.subtitle
            && self.icon == other.icon
            && self.properties == other.properties
            && self.relations == other.relations
    }
}

/// Something that can be done with an item.
///
/// `params` carries what whoever offered the action already worked out for
/// this item (for a configured action, the command to run). It is plain,
/// documented data, not a general bag: see [`Param`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Param>,
    /// This is the item's default action: what `act` does when no action is
    /// named. Declared by whoever offers the action, never inferred from
    /// position. An item may have at most one.
    #[serde(default, skip_serializing_if = "is_false")]
    pub default: bool,
    /// The id of another action this one replaces: that action is dropped
    /// and this one takes its place (and its default status). Without this,
    /// two adapters offering the same id is an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// The relation this action takes its second item from: the action is on
    /// a pair (a file and an app to open it with). `act` must be given a
    /// second item, and the core checks it is one the relation gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
    /// Whether carrying this action out is a use of the item, so the item
    /// ranks higher next time. True unless the action says otherwise (an
    /// invocation's `stop` is not a use of the invocation). On the wire it
    /// appears only when false.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub counts_as_use: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_true(b: &bool) -> bool {
    *b
}

fn yes() -> bool {
    true
}

/// A parameter value: text, or a list of text. Nothing else, on purpose; a
/// richer shape needs a plan of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Param {
    Text(String),
    List(Vec<String>),
}

impl Action {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Action {
            id: id.into(),
            label: label.into(),
            params: BTreeMap::new(),
            default: false,
            replaces: None,
            with: None,
            counts_as_use: true,
        }
    }

    /// Declare that this action is on a pair: its second item comes from the
    /// relation `relation` of the first.
    pub fn with_relation(mut self, relation: impl Into<String>) -> Self {
        self.with = Some(relation.into());
        self
    }

    /// Mark this as the item's default action.
    pub fn as_default(mut self) -> Self {
        self.default = true;
        self
    }

    /// Say that carrying this action out is not a use of the item.
    pub fn not_a_use(mut self) -> Self {
        self.counts_as_use = false;
        self
    }

    /// Declare that this action replaces the one with id `id`.
    pub fn replacing(mut self, id: impl Into<String>) -> Self {
        self.replaces = Some(id.into());
        self
    }

    /// This action with one more parameter.
    pub fn with_param(mut self, name: impl Into<String>, value: Param) -> Self {
        self.params.insert(name.into(), value);
        self
    }

    /// A list parameter, if there is one by that name.
    pub fn list_param(&self, name: &str) -> Option<&[String]> {
        match self.params.get(name)? {
            Param::List(list) => Some(list),
            Param::Text(_) => None,
        }
    }
}

/// What the client knew at the moment it acted: its environment and working
/// directory. Either may be absent, and an integrator then falls back to the
/// daemon's own. The core never reads it; it only carries it to integrators.
/// See the slice 02 doc ("Context").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl Context {
    /// This process's own environment (names and values that are valid UTF-8)
    /// and current directory.
    pub fn from_process() -> Self {
        Context {
            env: Some(
                std::env::vars_os()
                    .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                    .collect(),
            ),
            cwd: std::env::current_dir()
                .ok()
                .and_then(|d| d.to_str().map(String::from)),
        }
    }

    /// This process's environment with `cwd` as the directory (for a client
    /// whose own directory means nothing, such as a launcher).
    pub fn from_process_in(cwd: impl Into<String>) -> Self {
        Context {
            cwd: Some(cwd.into()),
            ..Self::from_process()
        }
    }

    /// The value of `name` in the client's environment, if it sent one.
    pub fn var(&self, name: &str) -> Option<&str> {
        self.env.as_ref()?.get(name).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_actions(ids: &[(&str, bool)]) -> Item {
        let mut item = Item::new("x", "d", "t", "X");
        item.actions = ids
            .iter()
            .map(|(id, default)| {
                let a = Action::new(*id, *id);
                if *default { a.as_default() } else { a }
            })
            .collect();
        item
    }

    #[test]
    fn a_row_keeps_the_default_action_wherever_it_is_and_counts_the_rest() {
        let row = with_actions(&[("a", false), ("b", true), ("c", false)]).into_row();
        let ids: Vec<&str> = row.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!((ids, row.more_actions), (vec!["b"], 2));
    }

    #[test]
    fn a_row_without_a_default_keeps_none_and_counts_all() {
        let row = with_actions(&[("a", false), ("c", false)]).into_row();
        assert_eq!((row.actions.len(), row.more_actions), (0, 2));
        let none = with_actions(&[]).into_row();
        assert_eq!((none.actions.len(), none.more_actions), (0, 0));
    }

    #[test]
    fn a_row_with_one_action_says_nothing_more_and_the_wire_omits_the_count() {
        let row = with_actions(&[("a", true)]).into_row();
        assert_eq!(row.more_actions, 0);
        let json = serde_json::to_value(&row).unwrap();
        assert!(json.get("more_actions").is_none(), "{json}");
        let back: Item = serde_json::from_value(json).unwrap();
        assert_eq!(back.more_actions, 0);
    }

    #[test]
    fn a_relation_is_its_name_on_the_wire_and_loses_its_target_there() {
        let mut item = Item::new("x", "d", "t", "X");
        item.relations = vec![Relation::stored("folder", "/a"), Relation::queried("opens")];
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["relations"], serde_json::json!(["folder", "opens"]));
        let back: Item = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.relations,
            [Relation::queried("folder"), Relation::queried("opens")]
        );
    }
}
