//! Running `init.lua`: the sandbox, the `manifold` table, and turning what
//! the script declared into [`Config`].

use crate::rules::{Rule, check_template};
use crate::{Config, DefaultChoice, Settings, Source};
use manifold_core::Item;
use manifold_domains::{apps, commands, files};
use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, VmState};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How long a script may run. A script that loops forever must not hang the
/// daemon (or a reload).
const RUN_LIMIT: Duration = Duration::from_secs(2);
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// Load `path`. A missing file is not an error: it means "no configuration",
/// and the result says so ([`Source::Missing`]). `home` is what `~` and
/// `manifold.home` mean.
pub fn load(path: &Path, home: Option<&Path>) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mut config = run(&text, &format!("@{}", path.display()), home, RUN_LIMIT)?;
            config.source = Source::File(path.to_path_buf());
            Ok(config)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config {
            source: Source::Missing(path.to_path_buf()),
            ..Config::default()
        }),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Run a script given as text (tests and tooling).
pub fn load_str(script: &str, home: Option<&Path>) -> Result<Config, String> {
    run(script, "=init.lua", home, RUN_LIMIT)
}

#[derive(Default)]
struct Collected {
    settings: Settings,
    items: Vec<Item>,
    rules: Vec<Rule>,
    defaults: Vec<DefaultChoice>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SettingsSpec {
    terminal: Option<String>,
    opener: Option<String>,
    file_roots: Option<Vec<String>>,
    ignore: Option<Vec<String>>,
    prefixes: Option<std::collections::BTreeMap<String, PrefixSpec>>,
    shell: Option<ShellSpec>,
    weights: Option<std::collections::BTreeMap<String, f64>>,
}

/// The shell: a list of words (`{ "zsh", "-c" }`) or one string split on spaces.
#[derive(Deserialize)]
#[serde(untagged)]
enum ShellSpec {
    Text(String),
    Words(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultSpec {
    domain: String,
    #[serde(rename = "type")]
    kind: String,
    action: String,
}

/// A prefix setting: new text, or `false` to remove it.
#[derive(Deserialize)]
#[serde(untagged)]
enum PrefixSpec {
    Text(String),
    Off(bool),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemSpec {
    id: String,
    label: String,
    domain: String,
    #[serde(rename = "type")]
    kind: String,
    subtitle: Option<String>,
    /// The name before 0.5; still accepted in scripts.
    detail: Option<String>,
    icon: Option<String>,
    #[serde(default)]
    properties: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppliesTo {
    domain: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    has: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionSpec {
    id: String,
    label: String,
    applies_to: AppliesTo,
    run: Vec<String>,
    #[serde(default)]
    default: bool,
    replaces: Option<String>,
}

fn run(
    script: &str,
    chunk_name: &str,
    home: Option<&Path>,
    limit: Duration,
) -> Result<Config, String> {
    let lua = sandbox(limit).map_err(|e| format!("cannot start Lua: {e}"))?;
    let collected = Rc::new(RefCell::new(Collected::default()));
    declare(&lua, &collected, home).map_err(|e| format!("cannot start Lua: {e}"))?;
    lua.load(script)
        .set_name(chunk_name)
        .exec()
        .map_err(|e| clean(&e.to_string()))?;
    let Collected {
        settings,
        items,
        rules,
        defaults,
    } = collected.take();
    Ok(Config {
        settings,
        items,
        rules,
        defaults,
        source: Source::None,
    })
}

/// A Lua with only the parts a configuration needs: no `io`, no `package`
/// (so no `require`), no `debug`, and no way to run a program, delete a file
/// or load more code from disk. `os` keeps `getenv`, `date`, `time` and
/// `clock`. The script is the user's own, like a shell rc file; this is
/// about keeping *configuration* from doing things, so that the only way
/// Manifold ever runs a command is through an action rule.
fn sandbox(limit: Duration) -> mlua::Result<Lua> {
    let libs = StdLib::COROUTINE
        | StdLib::TABLE
        | StdLib::STRING
        | StdLib::UTF8
        | StdLib::MATH
        | StdLib::OS;
    let lua = Lua::new_with(libs, LuaOptions::default())?;
    let globals = lua.globals();
    for name in ["dofile", "loadfile", "load", "collectgarbage"] {
        globals.set(name, mlua::Value::Nil)?;
    }
    let os: Table = globals.get("os")?;
    for name in [
        "execute",
        "remove",
        "rename",
        "exit",
        "tmpname",
        "setlocale",
        "difftime",
    ] {
        os.set(name, mlua::Value::Nil)?;
    }
    lua.set_memory_limit(MEMORY_LIMIT)?;
    let deadline = Instant::now() + limit;
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            if Instant::now() > deadline {
                Err(mlua::Error::runtime(format!(
                    "the script ran for more than {} s and was stopped",
                    limit.as_secs_f32()
                )))
            } else {
                Ok(VmState::Continue)
            }
        },
    )?;
    Ok(lua)
}

/// Expand a leading `~` to `home`.
fn expand_home(text: &str, home: Option<&Path>) -> String {
    match (text, home) {
        ("~", Some(h)) => h.display().to_string(),
        (t, Some(h)) if t.starts_with("~/") => format!("{}/{}", h.display(), &t[2..]),
        _ => text.to_string(),
    }
}

/// Create the `manifold` table.
fn declare(lua: &Lua, collected: &Rc<RefCell<Collected>>, home: Option<&Path>) -> mlua::Result<()> {
    let table = lua.create_table()?;
    if let Some(home) = home {
        table.set("home", home.display().to_string())?;
    }
    let home = home.map(Path::to_path_buf);

    let c = Rc::clone(collected);
    let h = home.clone();
    table.set(
        "settings",
        lua.create_function(move |lua, value: mlua::Value| {
            let spec: SettingsSpec = lua.from_value(value).map_err(|e| context("settings", e))?;
            let mut c = c.borrow_mut();
            let s = &mut c.settings;
            s.terminal = spec.terminal.or(s.terminal.take());
            s.opener = spec.opener.or(s.opener.take());
            if let Some(roots) = spec.file_roots {
                let roots: Vec<String> =
                    roots.iter().map(|r| expand_home(r, h.as_deref())).collect();
                if let Some(bad) = roots.iter().find(|r| !r.starts_with('/')) {
                    return Err(mlua::Error::runtime(format!(
                        "manifold.settings: file_roots needs absolute paths (or ~/...), got '{bad}'"
                    )));
                }
                s.file_roots = Some(roots);
            }
            if let Some(ignore) = spec.ignore {
                s.ignore = ignore;
            }
            if let Some(shell) = spec.shell {
                let words: Vec<String> = match shell {
                    ShellSpec::Text(t) => t.split_whitespace().map(String::from).collect(),
                    ShellSpec::Words(w) => w,
                };
                if words.is_empty() || words.iter().any(String::is_empty) {
                    return Err(mlua::Error::runtime(
                        "manifold.settings: shell needs a program and its flag, like { \"sh\", \"-c\" }",
                    ));
                }
                s.shell = Some(words);
            }
            for (domain, points) in spec.weights.into_iter().flatten() {
                if points.fract() != 0.0 || !(-100.0..=100.0).contains(&points) {
                    return Err(mlua::Error::runtime(format!(
                        "manifold.settings: weights.{domain} must be a whole number of points from -100 to 100, got {points}"
                    )));
                }
                s.weights.insert(domain, points as i32);
            }
            for (name, value) in spec.prefixes.into_iter().flatten() {
                s.prefixes.insert(
                    name.clone(),
                    match value {
                        PrefixSpec::Text(text) => Some(text),
                        PrefixSpec::Off(false) => None,
                        PrefixSpec::Off(true) => {
                            return Err(mlua::Error::runtime(format!(
                                "manifold.settings: prefixes.{name} must be a text, or false to remove it"
                            )));
                        }
                    },
                );
            }
            Ok(())
        })?,
    )?;

    let c = Rc::clone(collected);
    let h = home.clone();
    table.set(
        "item",
        lua.create_function(move |lua, value: mlua::Value| {
            let spec: ItemSpec = lua.from_value(value).map_err(|e| context("item", e))?;
            let item = build_item(spec, h.as_deref()).map_err(|e| context("item", e))?;
            c.borrow_mut().items.push(item);
            Ok(())
        })?,
    )?;

    let c = Rc::clone(collected);
    table.set(
        "default",
        lua.create_function(move |lua, value: mlua::Value| {
            let spec: DefaultSpec = lua.from_value(value).map_err(|e| context("default", e))?;
            let mut c = c.borrow_mut();
            if let Some(first) = c
                .defaults
                .iter()
                .find(|d| d.domain == spec.domain && d.kind == spec.kind)
            {
                return Err(context(
                    "default",
                    format!(
                        "{}/{} already has default '{}' (set earlier in this script)",
                        spec.domain, spec.kind, first.action
                    ),
                ));
            }
            c.defaults.push(DefaultChoice {
                domain: spec.domain,
                kind: spec.kind,
                action: spec.action,
            });
            Ok(())
        })?,
    )?;

    let c = Rc::clone(collected);
    table.set(
        "action",
        lua.create_function(move |lua, value: mlua::Value| {
            let spec: ActionSpec = lua.from_value(value).map_err(|e| context("action", e))?;
            let rule = build_rule(spec).map_err(|e| context("action", e))?;
            c.borrow_mut().rules.push(rule);
            Ok(())
        })?,
    )?;

    lua.globals().set("manifold", table)
}

fn context(function: &str, e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(format!("manifold.{function}: {}", clean(&e.to_string())))
}

/// mlua's messages end with a stack traceback of its own internals; keep the
/// reason and the script's own lines.
fn clean(message: &str) -> String {
    let message = message.strip_prefix("runtime error: ").unwrap_or(message);
    message
        .lines()
        .filter(|l| !l.contains("[C]:") && !l.trim().is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_item(spec: ItemSpec, home: Option<&Path>) -> Result<Item, String> {
    for (field, value) in [
        ("id", &spec.id),
        ("label", &spec.label),
        ("domain", &spec.domain),
        ("type", &spec.kind),
    ] {
        if value.trim().is_empty() {
            return Err(format!("{field} must not be empty"));
        }
    }
    let mut item = Item::new(&spec.id, &spec.domain, &spec.kind, &spec.label);
    item.subtitle = spec.subtitle.or(spec.detail);
    item.icon = spec.icon;
    item.properties = spec.properties;
    // A path means the same thing in any item, so `~` works in all of them.
    if let Some(Value::String(path)) = item.properties.get_mut(files::prop::PATH) {
        *path = expand_home(path, home);
    }
    let id = &item.id;
    match item.domain.as_str() {
        files::DOMAIN if files::path_of(&item).is_none() => Err(format!(
            "'{id}': a files item needs type 'file' or 'folder' and a `path` \
             property that is an absolute path (or starts with ~/)"
        )),
        apps::DOMAIN
            if commands::command_for(
                &item,
                &manifold_core::Action::new(apps::ACTION_LAUNCH, ""),
            )
            .is_none()
                || item.kind != apps::TYPE_APP =>
        {
            Err(format!(
                "'{id}': an apps item needs type 'app' and a non-empty `argv` list \
                 in its properties"
            ))
        }
        _ => Ok(item),
    }
}

fn build_rule(spec: ActionSpec) -> Result<Rule, String> {
    if spec.id.trim().is_empty() || spec.label.trim().is_empty() {
        return Err("id and label must not be empty".into());
    }
    if spec.applies_to.domain.trim().is_empty() {
        return Err("applies_to.domain must not be empty".into());
    }
    check_template(&spec.run).map_err(|e| format!("'{}': {e}", spec.id))?;
    if spec
        .replaces
        .as_deref()
        .is_some_and(|r| r.trim().is_empty())
    {
        return Err(format!("'{}': replaces must name an action id", spec.id));
    }
    Ok(Rule {
        id: spec.id,
        label: spec.label,
        domain: spec.applies_to.domain,
        kind: spec.applies_to.kind,
        has: spec.applies_to.has,
        run: spec.run,
        default: spec.default,
        replaces: spec.replaces,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> &'static Path {
        Path::new("/home/test")
    }

    fn ok(script: &str) -> Config {
        load_str(script, Some(home())).unwrap_or_else(|e| panic!("{e}"))
    }

    fn err(script: &str) -> String {
        load_str(script, Some(home())).unwrap_err()
    }

    #[test]
    fn prefixes_can_be_rebound_or_removed_by_name() {
        let c = ok(
            r#"manifold.settings{ prefixes = { commands = "!", files = false } }
                      manifold.settings{ prefixes = { calc = "=" } }"#,
        );
        let p = &c.settings.prefixes;
        assert_eq!(p["commands"].as_deref(), Some("!"));
        assert_eq!(p["files"], None);
        assert_eq!(p["calc"].as_deref(), Some("="));
        let e = err(r#"manifold.settings{ prefixes = { commands = true } }"#);
        assert!(
            e.contains("prefixes.commands must be a text, or false"),
            "{e}"
        );
    }

    #[test]
    fn weights_are_whole_points_by_domain_name() {
        let c = ok(r#"manifold.settings{ weights = { apps = 40, files = -10 } }
                      manifold.settings{ weights = { commands = 5 } }"#);
        assert_eq!(c.settings.weights["apps"], 40);
        assert_eq!(c.settings.weights["files"], -10);
        assert_eq!(c.settings.weights["commands"], 5);
        for bad in ["{ apps = 1.5 }", "{ apps = 101 }", "{ apps = -101 }"] {
            let e = err(&format!("manifold.settings{{ weights = {bad} }}"));
            assert!(e.contains("weights.apps"), "{bad}: {e}");
        }
        let e = err("manifold.settings{ weights = { apps = 'x' } }");
        assert!(e.contains("invalid type"), "a word is not points: {e}");
    }

    #[test]
    fn the_shell_is_a_word_list_or_a_string_and_must_not_be_empty() {
        let c = ok(r#"manifold.settings{ shell = { "zsh", "-c" } }"#);
        assert_eq!(c.settings.shell, Some(vec!["zsh".into(), "-c".into()]));
        let c = ok(r#"manifold.settings{ shell = "bash -c" }"#);
        assert_eq!(c.settings.shell, Some(vec!["bash".into(), "-c".into()]));
        for bad in [r#""""#, r#"{ "" }"#] {
            let e = err(&format!("manifold.settings{{ shell = {bad} }}"));
            assert!(
                e.contains("shell needs a program and its flag"),
                "{bad}: {e}"
            );
        }
        // An empty table is not a list of words.
        assert!(err("manifold.settings{ shell = {} }").contains("manifold.settings"));
    }

    #[test]
    fn default_names_the_action_for_a_kind_and_naming_a_kind_twice_is_an_error() {
        let c = ok(
            r#"manifold.default{ domain = "commands", type = "command", action = "show" }
                      manifold.default{ domain = "files", type = "file", action = "edit" }"#,
        );
        assert_eq!(c.defaults.len(), 2);
        assert_eq!(
            (
                c.defaults[0].domain.as_str(),
                c.defaults[0].kind.as_str(),
                c.defaults[0].action.as_str()
            ),
            ("commands", "command", "show")
        );
        let e = err(
            r#"manifold.default{ domain = "a", type = "b", action = "x" }
                       manifold.default{ domain = "a", type = "b", action = "y" }"#,
        );
        assert!(
            e.contains("manifold.default") && e.contains("a/b already has default 'x'"),
            "{e}"
        );
        let e = err(r#"manifold.default{ domain = "a", action = "x" }"#);
        assert!(e.contains("manifold.default"), "{e}");
        let e = err(r#"manifold.default{ domain = "a", type = "b", action = "x", extra = 1 }"#);
        assert!(e.contains("manifold.default"), "{e}");
    }

    #[test]
    fn an_empty_script_is_an_empty_config() {
        let c = ok("");
        assert!(c.items.is_empty() && c.rules.is_empty());
        assert_eq!(c.settings, Settings::default());
    }

    #[test]
    fn settings_are_read_and_home_is_expanded_in_roots() {
        let c = ok(
            r#"manifold.settings{ terminal = "kitty", opener = "gio open",
                       file_roots = { "~", "~/work", "/mnt/x" }, ignore = { "*.o" } }"#,
        );
        assert_eq!(c.settings.terminal.as_deref(), Some("kitty"));
        assert_eq!(c.settings.opener.as_deref(), Some("gio open"));
        assert_eq!(
            c.settings.file_roots.unwrap(),
            ["/home/test", "/home/test/work", "/mnt/x"]
        );
        assert_eq!(c.settings.ignore, ["*.o"]);
    }

    #[test]
    fn a_later_settings_call_changes_only_what_it_names() {
        let c = ok(r#"manifold.settings{ terminal = "a", opener = "x" }
                      manifold.settings{ terminal = "b" }"#);
        assert_eq!(c.settings.terminal.as_deref(), Some("b"));
        assert_eq!(c.settings.opener.as_deref(), Some("x"));
    }

    #[test]
    fn a_folder_item_gets_its_path_expanded() {
        let c = ok(
            r#"manifold.item{ id = "proj:m", label = "Manifold", domain = "files",
                       type = "folder", properties = { path = "~/Projects/manifold" } }"#,
        );
        let item = &c.items[0];
        assert_eq!(files::path_of(item), Some("/home/test/Projects/manifold"));
        assert!(files::is_folder(item));
    }

    #[test]
    fn an_app_item_with_nested_properties_is_kept_whole() {
        let c = ok(
            r#"manifold.item{ id = "app:n", label = "Notes", domain = "apps", type = "app",
              properties = { argv = { "kitty", "nvim" }, terminal = false,
                extra_actions = { { id = "new", label = "New", argv = { "kitty" } } } } }"#,
        );
        let item = &c.items[0];
        assert_eq!(
            item.properties["argv"],
            serde_json::json!(["kitty", "nvim"])
        );
        assert_eq!(item.properties["extra_actions"][0]["id"], "new");
    }

    #[test]
    fn items_can_be_generated_with_ordinary_lua() {
        let c = ok(r#"for _, n in ipairs{ "a", "b", "c" } do
                        manifold.item{ id = "p:" .. n, label = n, domain = "files", type = "folder",
                                       properties = { path = manifold.home .. "/" .. n } }
                      end"#);
        let ids: Vec<_> = c.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["p:a", "p:b", "p:c"]);
    }

    #[test]
    fn actions_become_rules() {
        let c = ok(r#"manifold.action{ id = "edit", label = "Edit",
                       applies_to = { domain = "files", type = "file", has = { "path" } },
                       run = { "kitty", "nvim", "{path}" },
                       default = true, replaces = "open" }"#);
        let r = &c.rules[0];
        assert!(r.default);
        assert_eq!(r.replaces.as_deref(), Some("open"));
        assert_eq!((r.id.as_str(), r.domain.as_str()), ("edit", "files"));
        assert_eq!(r.kind.as_deref(), Some("file"));
        assert_eq!(r.has, ["path"]);
        assert_eq!(r.run, ["kitty", "nvim", "{path}"]);
    }

    #[test]
    fn mistakes_are_named_with_the_function_and_the_field() {
        let e = err(r#"manifold.settings{ terminl = "kitty" }"#);
        assert!(
            e.contains("manifold.settings") && e.contains("terminl"),
            "{e}"
        );
        let e = err(r#"manifold.item{ id = "x", label = "X", domain = "files" }"#);
        assert!(e.contains("manifold.item") && e.contains("type"), "{e}");
        let e = err(
            r#"manifold.item{ id = "x", label = "X", domain = "files", type = "folder",
                         properties = { path = "relative" } }"#,
        );
        assert!(e.contains("absolute path"), "{e}");
        let e = err(r#"manifold.item{ id = "x", label = "X", domain = "apps", type = "app" }"#);
        assert!(e.contains("argv"), "{e}");
        let e = err(r#"manifold.action{ id = "x", label = "X",
                         applies_to = { domain = "files" }, run = { "ls", "{path" } }"#);
        assert!(e.contains("never closed"), "{e}");
        let e = err(r#"manifold.settings{ file_roots = { "relative" } }"#);
        assert!(e.contains("absolute"), "{e}");
    }

    #[test]
    fn a_lua_syntax_error_is_reported_with_the_line() {
        let e = err("local x = \n  = 3");
        assert!(e.contains("init.lua:2"), "{e}");
    }

    #[test]
    fn the_script_cannot_run_programs_or_touch_files() {
        for code in [
            "os.execute('true')",
            "os.remove('/tmp/x')",
            "os.exit(0)",
            "io.open('/etc/passwd')",
            "require('os')",
            "dofile('/etc/passwd')",
            "loadfile('/etc/passwd')",
            "debug.getinfo(1)",
        ] {
            assert!(load_str(code, None).is_err(), "{code} should fail");
        }
        // What configuration plausibly needs still works.
        assert!(load_str("assert(os.getenv('PATH') ~= nil); assert(os.date())", None).is_ok());
    }

    #[test]
    fn it_is_lua_5_4_built_in() {
        // The vendored copy, so nothing about the user's system Lua matters.
        assert!(load_str("assert(_VERSION == 'Lua 5.4')", None).is_ok());
    }

    #[test]
    fn a_runaway_script_is_stopped() {
        let started = Instant::now();
        let e = run("while true do end", "=t", None, Duration::from_millis(200)).unwrap_err();
        assert!(e.contains("was stopped"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_script_that_eats_memory_is_stopped() {
        let e = err("local t = {} for i = 1, 1e9 do t[i] = string.rep('x', 1000) .. i end");
        assert!(e.to_lowercase().contains("memory"), "{e}");
    }

    #[test]
    fn a_missing_file_is_no_configuration_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let c = load(&path, None).unwrap();
        assert_eq!(c.source, Source::Missing(path.clone()));
        std::fs::write(&path, "manifold.settings{ terminal = 'xterm' }").unwrap();
        let c = load(&path, None).unwrap();
        assert_eq!(c.source, Source::File(path));
        assert_eq!(c.settings.terminal.as_deref(), Some("xterm"));
    }
}
