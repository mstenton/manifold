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
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub properties: Map<String, Value>,
    #[serde(default)]
    pub actions: Vec<Action>,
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
            detail: None,
            icon: None,
            properties: Map::new(),
            actions: Vec::new(),
        }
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
}

fn is_false(b: &bool) -> bool {
    !*b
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
        }
    }

    /// Mark this as the item's default action.
    pub fn as_default(mut self) -> Self {
        self.default = true;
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
