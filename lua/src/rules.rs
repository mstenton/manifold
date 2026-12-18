//! Action rules: "offer this action on every item that looks like this, and
//! run this command". A rule is data; [`LuaActions`] is the adapter that
//! applies the rules.

use manifold_core::{Action, Adapter, Item, Param};
use manifold_domains::commands::PARAM_ARGV;
use serde_json::Value;

/// One `manifold.action{...}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub id: String,
    pub label: String,
    pub domain: String,
    /// Only items of this type, if set.
    pub kind: Option<String>,
    /// Only items that have all these properties.
    pub has: Vec<String>,
    /// The command: program first, each word possibly containing
    /// `{placeholders}` (see `fill`).
    pub run: Vec<String>,
}

impl Rule {
    fn matches(&self, item: &Item) -> bool {
        item.domain == self.domain
            && self.kind.as_ref().is_none_or(|k| *k == item.kind)
            && self.has.iter().all(|p| item.properties.contains_key(p))
    }
}

/// Check a command template for mistakes a script author can fix: an empty
/// command, a stray brace, an empty `{}`.
pub(crate) fn check_template(run: &[String]) -> Result<(), String> {
    if run.is_empty() || run[0].is_empty() {
        return Err("`run` needs at least the program to run".into());
    }
    for word in run {
        walk(word, &mut |_| {}).map_err(|e| format!("in `{word}`: {e}"))?;
    }
    Ok(())
}

/// Walk a template, calling `name` for each `{placeholder}`. `{{` and `}}`
/// are literal braces.
fn walk(word: &str, name: &mut dyn FnMut(&str)) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut placeholder = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) if c.is_ascii_alphanumeric() || c == '_' => placeholder.push(c),
                        Some(c) => return Err(format!("unexpected '{c}' inside {{...}}")),
                        None => return Err("a '{' is never closed (write '{{' for a brace)".into()),
                    }
                }
                if placeholder.is_empty() {
                    return Err("empty {} (write '{{}}' for braces)".into());
                }
                name(&placeholder);
                out.push('\u{0}');
                out.push_str(&placeholder);
                out.push('\u{0}');
            }
            '}' => return Err("a '}' has no '{' (write '}}' for a brace)".into()),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// The text a placeholder stands for on this item: `id`, `label`, `detail`,
/// or a property holding a string, number or true/false.
fn value_of(item: &Item, name: &str) -> Option<String> {
    match name {
        "id" => return Some(item.id.clone()),
        "label" => return Some(item.label.clone()),
        "detail" => return item.detail.clone(),
        _ => {}
    }
    match item.properties.get(name)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Fill a template's placeholders from `item`. `None` when one has no value
/// there, so a rule needing `{path}` is simply not offered on an item
/// without one.
fn fill(word: &str, item: &Item) -> Option<String> {
    let mut missing = false;
    let marked = walk(word, &mut |n| missing |= value_of(item, n).is_none()).ok()?;
    if missing {
        return None;
    }
    // `walk` marks each placeholder as \0name\0; swap in the values.
    let mut out = String::new();
    let mut parts = marked.split('\u{0}');
    while let Some(text) = parts.next() {
        out.push_str(text);
        if let Some(name) = parts.next() {
            out.push_str(&value_of(item, name)?);
        }
    }
    Some(out)
}

/// Offers the script's action rules on any item they match, whoever
/// provided it. The command is worked out here, per item, and travels in the
/// action's `argv` parameter; nothing here runs it.
pub struct LuaActions {
    rules: Vec<Rule>,
}

impl LuaActions {
    pub fn new(rules: Vec<Rule>) -> Self {
        LuaActions { rules }
    }
}

impl Adapter for LuaActions {
    fn name(&self) -> &str {
        "lua actions"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        self.rules
            .iter()
            .filter(|r| r.matches(item))
            .filter_map(|r| {
                let argv: Option<Vec<String>> = r.run.iter().map(|w| fill(w, item)).collect();
                Some(Action::new(&r.id, &r.label).with_param(PARAM_ARGV, Param::List(argv?)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(run: &[&str]) -> Rule {
        Rule {
            id: "edit".into(),
            label: "Edit".into(),
            domain: "files".into(),
            kind: Some("file".into()),
            has: vec!["path".into()],
            run: run.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn file(path: &str) -> Item {
        let mut item = Item::new(path, "files", "file", "name with space.txt");
        item.properties.insert("path".into(), json!(path));
        item.properties.insert("size".into(), json!(12));
        item
    }

    fn argv(actions: &[Action]) -> Vec<String> {
        actions[0].list_param("argv").unwrap().to_vec()
    }

    #[test]
    fn placeholders_become_one_word_each_even_with_spaces() {
        let adapter = LuaActions::new(vec![rule(&["nvim", "{path}", "--tag={label}"])]);
        let actions = adapter.actions(&file("/a b/c.txt"));
        assert_eq!(
            argv(&actions),
            ["nvim", "/a b/c.txt", "--tag=name with space.txt"]
        );
    }

    #[test]
    fn numbers_and_braces_work() {
        let adapter = LuaActions::new(vec![rule(&["x", "{size}", "{{literal}}"])]);
        assert_eq!(
            argv(&adapter.actions(&file("/p"))),
            ["x", "12", "{literal}"]
        );
    }

    #[test]
    fn a_rule_applies_only_to_what_it_says() {
        let adapter = LuaActions::new(vec![rule(&["nvim", "{path}"])]);
        let mut folder = file("/p");
        folder.kind = "folder".into();
        assert!(adapter.actions(&folder).is_empty(), "wrong type");
        let mut other = file("/p");
        other.domain = "apps".into();
        assert!(adapter.actions(&other).is_empty(), "wrong domain");
        let mut no_path = file("/p");
        no_path.properties.clear();
        assert!(adapter.actions(&no_path).is_empty(), "missing property");
    }

    #[test]
    fn a_placeholder_with_no_value_means_no_action() {
        let mut r = rule(&["open-in", "{project}"]);
        r.has.clear();
        let adapter = LuaActions::new(vec![r]);
        assert!(adapter.actions(&file("/p")).is_empty());
    }

    #[test]
    fn broken_templates_are_refused_with_a_reason() {
        for bad in ["{path", "path}", "{}", "{pa th}"] {
            let err = check_template(&["x".into(), bad.into()]).unwrap_err();
            assert!(err.contains(bad), "{err}");
        }
        assert!(check_template(&[]).is_err());
        assert!(check_template(&["x".into(), "{path}".into(), "{{}}".into()]).is_ok());
    }
}
