//! The item and action model: all a client ever sees.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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

/// Something that can be done with an item. No parameters in 0.x.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub id: String,
    pub label: String,
}

impl Action {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Action {
            id: id.into(),
            label: label.into(),
        }
    }
}
