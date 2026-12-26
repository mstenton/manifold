//! Action rules: "offer this action on every item that looks like this, and
//! run this command". A rule is data; [`LuaActions`] is the adapter that
//! applies the rules.

use manifold_core::protocol::Check;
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
    /// Make this the item's default action (an error if the item already
    /// has another default, unless this replaces it).
    pub default: bool,
    /// The id of an action this one replaces, and takes the place of.
    pub replaces: Option<String>,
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

/// The text a placeholder stands for on this item: `terminal` (the terminal
/// setting, whatever the item), `id`, `label`, `detail`, or a property
/// holding a string, number or true/false.
fn value_of(item: &Item, terminal: Option<&str>, name: &str) -> Option<String> {
    match name {
        "terminal" => return terminal.map(String::from),
        "id" => return Some(item.id.clone()),
        "label" => return Some(item.label.clone()),
        "subtitle" | "detail" => return item.subtitle.clone(),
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
fn fill(word: &str, item: &Item, terminal: Option<&str>) -> Option<String> {
    let mut missing = false;
    let marked = walk(word, &mut |n| {
        missing |= value_of(item, terminal, n).is_none()
    })
    .ok()?;
    if missing {
        return None;
    }
    // `walk` marks each placeholder as \0name\0; swap in the values.
    let mut out = String::new();
    let mut parts = marked.split('\u{0}');
    while let Some(text) = parts.next() {
        out.push_str(text);
        if let Some(name) = parts.next() {
            out.push_str(&value_of(item, terminal, name)?);
        }
    }
    Some(out)
}

/// Offers the script's action rules on any item they match, whoever
/// provided it. The command is worked out here, per item, and travels in the
/// action's `argv` parameter; nothing here runs it.
pub struct LuaActions {
    rules: Vec<Rule>,
    terminal: Option<String>,
}

impl LuaActions {
    /// `terminal` is the terminal setting, what `{terminal}` stands for.
    pub fn new(rules: Vec<Rule>, terminal: Option<String>) -> Self {
        LuaActions { rules, terminal }
    }

    /// The command for one rule on one item.
    fn argv(&self, rule: &Rule, item: &Item) -> Option<Vec<String>> {
        let terminal = self.terminal.as_deref();
        let mut argv = Vec::new();
        for word in &rule.run {
            if word == "{terminal}" {
                // A setting like "kitty --single-instance" is several words.
                argv.extend(terminal?.split_whitespace().map(String::from));
            } else {
                argv.push(fill(word, item, terminal)?);
            }
        }
        (!argv.is_empty()).then_some(argv)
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
                let mut action = Action::new(&r.id, &r.label)
                    .with_param(PARAM_ARGV, Param::List(self.argv(r, item)?));
                action.default = r.default;
                action.replaces = r.replaces.clone();
                Some(action)
            })
            .collect()
    }

    /// Every rule that replaces a built-in action is listed, so a changed
    /// `open` is never a surprise.
    fn diagnose(&self) -> Vec<Check> {
        self.rules
            .iter()
            .filter_map(|r| {
                let target = r.replaces.as_ref()?;
                Some(Check::ok(
                    "action replaced",
                    format!(
                        "rule '{}' replaces '{target}' on {}{} items{}",
                        r.id,
                        r.domain,
                        r.kind
                            .as_ref()
                            .map(|k| format!(" ({k})"))
                            .unwrap_or_default(),
                        if r.default {
                            " and is their default"
                        } else {
                            ""
                        }
                    ),
                ))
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
            default: false,
            replaces: None,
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
        let adapter = LuaActions::new(vec![rule(&["nvim", "{path}", "--tag={label}"])], None);
        let actions = adapter.actions(&file("/a b/c.txt"));
        assert_eq!(
            argv(&actions),
            ["nvim", "/a b/c.txt", "--tag=name with space.txt"]
        );
    }

    #[test]
    fn numbers_and_braces_work() {
        let adapter = LuaActions::new(vec![rule(&["x", "{size}", "{{literal}}"])], None);
        assert_eq!(
            argv(&adapter.actions(&file("/p"))),
            ["x", "12", "{literal}"]
        );
    }

    #[test]
    fn a_rule_applies_only_to_what_it_says() {
        let adapter = LuaActions::new(vec![rule(&["nvim", "{path}"])], None);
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
    fn terminal_is_the_setting_split_into_words_and_never_an_item_property() {
        let rule = rule(&["{terminal}", "nvim", "{path}"]);
        let mut item = file("/p");
        item.properties.insert("terminal".into(), json!(true));
        let with = LuaActions::new(vec![rule.clone()], Some("kitty --single-instance".into()));
        assert_eq!(
            argv(&with.actions(&item)),
            ["kitty", "--single-instance", "nvim", "/p"]
        );
        // Inside a longer word it is the setting as written.
        let inside = LuaActions::new(
            vec![self::rule(&["sh", "-c", "{terminal} {path}"])],
            Some("foot".into()),
        );
        assert_eq!(argv(&inside.actions(&item)), ["sh", "-c", "foot /p"]);
        // No terminal setting: the rule is not offered.
        let without = LuaActions::new(vec![rule], None);
        assert!(without.actions(&item).is_empty());
    }

    #[test]
    fn default_and_replaces_travel_with_the_action_and_doctor_lists_replacements() {
        let mut r = rule(&["nvim", "{path}"]);
        r.id = "open-in-editor".into();
        r.default = true;
        r.replaces = Some("open".into());
        let adapter = LuaActions::new(vec![r], None);
        let actions = adapter.actions(&file("/p"));
        assert!(actions[0].default);
        assert_eq!(actions[0].replaces.as_deref(), Some("open"));
        let checks = adapter.diagnose();
        assert_eq!(checks.len(), 1);
        assert!(
            checks[0]
                .detail
                .contains("'open-in-editor' replaces 'open'"),
            "{}",
            checks[0].detail
        );
        // A rule that replaces nothing is not listed.
        assert!(
            LuaActions::new(vec![rule(&["x"])], None)
                .diagnose()
                .is_empty()
        );
    }

    #[test]
    fn a_placeholder_with_no_value_means_no_action() {
        let mut r = rule(&["open-in", "{project}"]);
        r.has.clear();
        let adapter = LuaActions::new(vec![r], None);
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
