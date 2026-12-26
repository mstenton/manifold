//! How results look on a terminal. `--json` prints the same objects the
//! daemon sends (unstable until 1.0); the plain form is for people.

use manifold_core::client::QueryResult;
use manifold_core::protocol::{Check, CheckState, StatusInfo, WireRank};

pub fn status(status: &StatusInfo, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(status).expect("status serialises")
        );
        return;
    }
    println!("manifold {} (daemon pid {})", status.version, status.pid);
    println!(
        "up {}s, {} connected client(s)",
        status.uptime_s, status.clients
    );
    if status.components.is_empty() {
        println!("components: none loaded");
    } else {
        for c in &status.components {
            println!("{:<11} {}", c.role, c.name);
        }
    }
}

pub fn doctor(checks: &[Check], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(checks).expect("checks serialise")
        );
        return;
    }
    for check in checks {
        let tag = match check.state {
            CheckState::Ok => "ok",
            CheckState::Missing => "missing",
            CheckState::Degraded => "degraded",
        };
        println!("{tag:<9}{}: {}", check.name, check.detail);
        if let Some(cost) = &check.cost {
            println!("{:<9}costs: {cost}", "");
        }
    }
}

/// The result as JSON: the items in the order the daemon ranked them, each
/// with a `rank` object (`class`, `score`, `group`, and `parts` when asked).
fn items_json(result: &QueryResult) -> String {
    let mut value = serde_json::to_value(result).expect("items serialise");
    let ranks = value
        .as_object_mut()
        .and_then(|o| o.remove("ranks"))
        .and_then(|r| r.as_array().cloned())
        .unwrap_or_default();
    if let Some(items) = value.get_mut("items").and_then(|i| i.as_array_mut()) {
        for (item, rank) in items.iter_mut().zip(ranks) {
            item["rank"] = rank;
        }
    }
    value.to_string()
}

/// Why a result is where it is, in one line: the class (compared first), then
/// the score and what it is made of.
fn explanation(rank: &WireRank) -> String {
    let class = manifold_core::Class(rank.class);
    let mut line = format!(
        "class {}: {}; score {}",
        rank.class,
        class.describe(),
        rank.score
    );
    if !rank.parts.is_empty() {
        let parts: Vec<String> = rank
            .parts
            .iter()
            .map(|p| format!("{} {:+}", p.what, p.points))
            .collect();
        line.push_str(&format!(" = {}", parts.join(", ")));
    }
    if rank.group != 0 {
        line.push_str(&format!("; group {}", rank.group));
    }
    line
}

/// One line per item: label, id, and the actions on offer. Aligned columns.
/// A note about partial results goes to stderr so pipes stay clean.
pub fn items(result: &QueryResult, json: bool, explain: bool) {
    if json {
        println!("{}", items_json(result));
        return;
    }
    let width =
        |f: fn(&manifold_core::Item) -> usize| result.items.iter().map(f).max().unwrap_or(0);
    let now = manifold_domains::commands::unix_now();
    // A run's label and a command's last run read from the clock here, as in
    // rofi: the daemon's items hold the time, never the words.
    let label_of = |i: &manifold_core::Item| manifold_domains::commands::shown_label(i, now);
    let label_w = result
        .items
        .iter()
        .map(|i| label_of(i).chars().count())
        .max()
        .unwrap_or(0);
    let id_w = width(|i| i.id.chars().count());
    for (n, item) in result.items.iter().enumerate() {
        let actions: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
        // A row carries its default action and the count of the rest.
        let more = match item.more_actions {
            0 => String::new(),
            n if actions.is_empty() => format!("(+{n})"),
            n => format!(" (+{n})"),
        };
        let note = manifold_domains::commands::shown_note(item, now)
            .map(|n| format!("  ({n})"))
            .unwrap_or_default();
        println!(
            "{:<label_w$}  {:<id_w$}  {}{more}{note}",
            label_of(item),
            item.id,
            actions.join(", ")
        );
        if let (true, Some(rank)) = (explain, result.ranks.get(n)) {
            println!("    {}", explanation(rank));
        }
    }
    if result.partial {
        eprintln!("(partial results: the search was cut short)");
    }
}

/// One item by id: `--json` prints it (with its actions); otherwise its fields.
pub fn item(id: &str, item: Option<&manifold_core::Item>, json: bool) {
    match (item, json) {
        (Some(item), true) => println!("{}", serde_json::to_string(item).expect("item serialises")),
        (None, true) => println!("{}", serde_json::json!({"id": id, "item": null})),
        (Some(item), false) => {
            println!("{}  ({} {})", item.label, item.domain, item.kind);
            println!("id: {}", item.id);
            if let Some(subtitle) = &item.subtitle {
                println!("subtitle: {subtitle}");
            }
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            if let Some(place) = manifold_domains::files::location(item, home.as_deref()) {
                println!("in: {place}");
            }
            if !item.relations.is_empty() {
                let names: Vec<&str> = item.relations.iter().map(|r| r.name.as_str()).collect();
                println!("relations: {}", names.join(", "));
            }
            for a in &item.actions {
                println!("action: {}  {}", a.id, a.label);
            }
        }
        (None, false) => {}
    }
}

/// An item's relations: `--json` prints the array (`null` for an unknown id).
pub fn relations(
    id: &str,
    relations: Option<&[manifold_core::protocol::RelationInfo]>,
    json: bool,
) {
    if json {
        println!(
            "{}",
            serde_json::to_string(&relations).expect("relations serialise")
        );
        return;
    }
    let Some(relations) = relations else { return };
    if relations.is_empty() {
        println!("{id} has no relations");
    }
    let width = relations.iter().map(|r| r.name.len()).max().unwrap_or(0);
    for r in relations {
        println!("{:<width$}  {:<8}  {}", r.name, r.kind, r.label);
    }
}

/// The prefix table, as a table or as a JSON array.
pub fn prefixes(prefixes: &[manifold_core::protocol::PrefixInfo], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(prefixes).expect("prefixes serialise")
        );
        return;
    }
    if prefixes.is_empty() {
        println!("no prefixes");
    }
    for p in prefixes {
        let text = p.text.as_deref().unwrap_or("(removed)");
        let label = p.scope_label.as_deref().unwrap_or("?");
        println!(
            "{text:<9} {:<10} {label} ({})  [{}, {}]",
            p.name, p.scope, p.provider, p.source
        );
    }
}

/// The scopes a query can name, as a table or as a JSON array.
pub fn scopes(scopes: &[manifold_core::protocol::ScopeInfo], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(scopes).expect("scopes serialise")
        );
        return;
    }
    for s in scopes {
        let prefixes = if s.prefixes.is_empty() {
            "no prefix".to_string()
        } else {
            format!("prefix {}", s.prefixes.join(", "))
        };
        println!(
            "{}  {}  ({} {}; {})",
            s.label, s.id, s.domain, s.kind, prefixes
        );
    }
}

/// `Ok(Some(id))` means "browse that next". Plain output is silent unless
/// there is something to browse; errors are printed by the caller.
pub fn acted(
    item: &str,
    action: Option<&str>,
    result: &Result<Option<String>, String>,
    json: bool,
) {
    if json {
        let value = match result {
            Ok(None) => serde_json::json!({"ok": true, "item": item, "action": action}),
            Ok(Some(browse)) => {
                serde_json::json!({"ok": true, "item": item, "action": action, "browse": browse})
            }
            Err(e) => serde_json::json!({"ok": false, "item": item, "action": action, "error": e}),
        };
        println!("{value}");
    } else if let Ok(Some(browse)) = result {
        println!("browse: {browse}");
    }
}

/// `--json` prints `{"ok": true}` or `{"ok": false, "error": ...}`; plain
/// output says so on success and leaves the failure to the caller.
pub fn reloaded(result: &Result<(), String>, json: bool) {
    if json {
        let value = match result {
            Ok(()) => serde_json::json!({"ok": true}),
            Err(e) => serde_json::json!({"ok": false, "error": e}),
        };
        println!("{value}");
    } else if result.is_ok() {
        println!("reloaded");
    }
}
