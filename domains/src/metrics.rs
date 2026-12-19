//! The metrics domain: numbers that describe the machine, and what they mean.
//!
//! *Meaning only.* Where a number is read from (`/proc`, a sensor, a service)
//! is a plugin's business; how it is drawn (a short label, a colour, a `%`
//! sign, a gauge) is the consumer's. Nothing here names either.
//!
//! One item type, `metric`. Its properties:
//! - `value`: a number. *Absent means no reading yet* (a value that is the
//!   difference between two readings has none until there are two), never zero.
//! - `unit`: what the number is counted in: [`mod@unit`].
//! - `quantity`: the kind of thing measured: [`quantity`]. Two metrics in one
//!   unit (a CPU's busy share and a battery's charge are both `percent`) differ
//!   here.
//!
//! The item has no `detail` and no `icon`, and no actions. Its `label` is its
//! plain name ("CPU use").

use manifold_core::Item;
use serde_json::Value;

pub const DOMAIN: &str = "metrics";
pub const TYPE_METRIC: &str = "metric";

pub mod prop {
    pub const VALUE: &str = "value";
    pub const UNIT: &str = "unit";
    pub const QUANTITY: &str = "quantity";
}

/// What a value is counted in.
pub mod unit {
    pub const PERCENT: &str = "percent";
    pub const BYTES: &str = "bytes";
    pub const CELSIUS: &str = "celsius";
}

/// The kind of thing measured.
pub mod quantity {
    pub const UTILISATION: &str = "utilisation";
    pub const MEMORY: &str = "memory";
    pub const TEMPERATURE: &str = "temperature";
}

/// A metric item. `value` is `None` while there is no reading yet.
pub fn metric(id: &str, label: &str, unit: &str, quantity: &str, value: Option<Value>) -> Item {
    let mut item = Item::new(id, DOMAIN, TYPE_METRIC, label);
    item.properties.insert(prop::UNIT.into(), unit.into());
    item.properties
        .insert(prop::QUANTITY.into(), quantity.into());
    if let Some(value) = value {
        item.properties.insert(prop::VALUE.into(), value);
    }
    item
}
