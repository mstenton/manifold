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
    let label_w = width(|i| i.label.chars().count());
    let id_w = width(|i| i.id.chars().count());
    for (n, item) in result.items.iter().enumerate() {
        let actions: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
        println!(
            "{:<label_w$}  {:<id_w$}  {}",
            item.label,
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
