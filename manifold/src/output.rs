//! How results look on a terminal. `--json` prints the same objects the
//! daemon sends (unstable until 1.0); the plain form is for people.

use manifold_core::client::QueryResult;
use manifold_core::protocol::{Check, CheckState, StatusInfo};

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

/// One line per item: label, id, and the actions on offer. Aligned columns.
/// A note about partial results goes to stderr so pipes stay clean.
pub fn items(result: &QueryResult, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(result).expect("items serialise")
        );
        return;
    }
    let width =
        |f: fn(&manifold_core::Item) -> usize| result.items.iter().map(f).max().unwrap_or(0);
    let label_w = width(|i| i.label.chars().count());
    let id_w = width(|i| i.id.chars().count());
    for item in &result.items {
        let actions: Vec<&str> = item.actions.iter().map(|a| a.id.as_str()).collect();
        println!(
            "{:<label_w$}  {:<id_w$}  {}",
            item.label,
            item.id,
            actions.join(", ")
        );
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
