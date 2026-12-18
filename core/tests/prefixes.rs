//! Prefixes and context, tested with fake providers. The core knows no prefix:
//! each test registers its own, and one test checks the core with none.

use manifold_core::engine::Engine;
use manifold_core::model::{Action, Context, Item};
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Adapter, Cancel, Client, Integrator, Outcome, Prefix, Provider, Query, Registry, Sink,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Answers to prefixes, and records what it was asked. Its scope item is
/// `<name>:scope`, labelled "<name> scope".
struct Prefixed {
    name: &'static str,
    prefixes: Vec<(&'static str, &'static str)>,
    asked: Mutex<Vec<(String, Option<String>)>>,
}

fn prefixed(name: &'static str, prefixes: &[(&'static str, &'static str)]) -> Arc<Prefixed> {
    Arc::new(Prefixed {
        name,
        prefixes: prefixes.to_vec(),
        asked: Mutex::default(),
    })
}

struct Handle(Arc<Prefixed>);

impl Provider for Handle {
    fn name(&self) -> &str {
        self.0.name
    }

    fn serves(&self, domain: &str) -> bool {
        domain == self.0.name
    }

    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        self.0
            .asked
            .lock()
            .unwrap()
            .push((q.text.clone(), q.scope.clone()));
        sink.emit(vec![Item::new(
            format!("{}:{}", self.0.name, q.text),
            self.0.name,
            "thing",
            q.text.clone(),
        )]);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        (id == format!("{}:scope", self.0.name))
            .then(|| Item::new(id, self.0.name, "scope", format!("{} scope", self.0.name)))
    }

    fn prefixes(&self) -> Vec<Prefix> {
        self.0
            .prefixes
            .iter()
            .map(|(name, text)| Prefix::new(*name, *text, format!("{}:scope", self.0.name)))
            .collect()
    }
}

fn registry(providers: &[&Arc<Prefixed>]) -> Result<Registry, String> {
    providers.iter().try_fold(Registry::new(), |r, p| {
        r.provider(Arc::new(Handle(Arc::clone(p))))
    })
}

/// Ask `text` with no domain or scope; returns (items' labels, final scope label).
fn ask(engine: &Engine, text: &str) -> (Vec<String>, Option<(String, String)>) {
    let mut labels = Vec::new();
    let outcome = engine.query(text, None, None, &Cancel::new(), &mut |items| {
        labels.extend(items.into_iter().map(|i| i.label));
    });
    (labels, outcome.scope.map(|s| (s.id, s.label)))
}

#[test]
fn a_prefix_turns_the_query_into_a_scoped_one_and_the_scope_comes_back_with_its_label() {
    let p = prefixed("cmds", &[("commands", ">")]);
    let engine = Engine::new(registry(&[&p]).unwrap());
    let (labels, scope) = ask(&engine, ">df -h");
    assert_eq!(labels, ["df -h"]);
    assert_eq!(scope, Some(("cmds:scope".into(), "cmds scope".into())));
    assert_eq!(
        p.asked.lock().unwrap()[0],
        ("df -h".to_string(), Some("cmds:scope".to_string()))
    );
}

#[test]
fn one_space_after_the_prefix_is_the_separator_and_a_second_is_kept() {
    let p = prefixed("cmds", &[("commands", ">")]);
    let engine = Engine::new(registry(&[&p]).unwrap());
    assert_eq!(ask(&engine, "> ls").0, ["ls"]);
    assert_eq!(ask(&engine, ">  ls").0, [" ls"]);
    assert_eq!(ask(&engine, ">").0, [""]);
}

#[test]
fn the_longest_matching_prefix_wins_in_either_registration_order() {
    let a = prefixed("one", &[("short", ">")]);
    let b = prefixed("two", &[("long", ">>")]);
    for providers in [[&a, &b], [&b, &a]] {
        let engine = Engine::new(registry(&providers).unwrap());
        let (labels, scope) = ask(&engine, ">>x");
        assert_eq!(labels, ["x"]);
        assert_eq!(scope.unwrap().0, "two:scope");
        assert_eq!(ask(&engine, ">x").1.unwrap().0, "one:scope");
    }
}

#[test]
fn a_query_that_is_already_scoped_or_limited_to_a_domain_is_not_rewritten() {
    let p = prefixed("cmds", &[("commands", ">")]);
    let engine = Engine::new(registry(&[&p]).unwrap());
    let mut labels = Vec::new();
    let mut collect = |items: Vec<Item>| labels.extend(items.into_iter().map(|i| i.label));
    engine.query(">x", Some("cmds"), None, &Cancel::new(), &mut collect);
    engine.query(">y", None, Some("cmds:scope"), &Cancel::new(), &mut collect);
    assert_eq!(labels, [">x", ">y"]);
}

#[test]
fn text_that_only_looks_like_a_prefix_elsewhere_is_left_alone() {
    let p = prefixed("cmds", &[("commands", ">")]);
    let engine = Engine::new(registry(&[&p]).unwrap());
    // Not at the start: no rewrite, so no provider serves an unscoped query
    // limited to nothing... it is asked as plain text.
    assert!(ask(&engine, "a > b").1.is_none());
    assert!(ask(&engine, " > b").1.is_none());
}

#[test]
fn the_core_with_no_prefix_registered_passes_every_text_through() {
    let engine = Engine::new(Registry::new());
    assert_eq!(ask(&engine, ">anything"), (vec![], None));
    assert!(engine.prefixes().is_empty());
}

#[test]
fn two_providers_claiming_one_prefix_text_is_an_error_naming_both_in_either_order() {
    let a = prefixed("alpha", &[("one", ">")]);
    let b = prefixed("beta", &[("two", ">")]);
    for (first, second) in [(&a, &b), (&b, &a)] {
        let err = registry(&[first, second]).err().expect("must be refused");
        assert!(err.contains("prefix '>'"), "{err}");
        assert!(err.contains("alpha") && err.contains("beta"), "{err}");
    }
}

#[test]
fn a_prefix_name_registered_twice_and_a_bad_text_are_refused() {
    let a = prefixed("alpha", &[("same", ">")]);
    let b = prefixed("beta", &[("same", "!")]);
    let err = registry(&[&a, &b]).err().unwrap();
    assert!(err.contains("prefix name 'same'") && err.contains("alpha") && err.contains("beta"));
    for bad in ["", "a b", " "] {
        let p = prefixed("cmds", &[("commands", bad)]);
        assert!(
            registry(&[&p]).err().unwrap().contains("not valid"),
            "{bad:?}"
        );
    }
}

#[test]
fn configuration_can_rebind_and_remove_a_prefix() {
    let a = prefixed("alpha", &[("commands", ">")]);
    let b = prefixed("beta", &[("files", "/")]);
    let r = registry(&[&a, &b])
        .unwrap()
        .rebind_prefixes([
            ("commands".to_string(), Some("!".to_string())),
            ("files".to_string(), None),
        ])
        .unwrap();
    let engine = Engine::new(r);
    assert_eq!(ask(&engine, "!x").1.unwrap().0, "alpha:scope");
    assert!(ask(&engine, ">x").1.is_none(), "the old text is gone");
    assert!(ask(&engine, "/x").1.is_none(), "a removed prefix is gone");
    let listed = engine.prefixes();
    assert!(listed.contains(&("commands".into(), "!".into(), "alpha".into())));
    assert!(listed.contains(&("files".into(), String::new(), "beta".into())));
    let doctor = engine.doctor();
    assert!(
        doctor
            .iter()
            .any(|c| c.name == "prefix" && c.detail.contains("! narrows"))
    );
    assert!(
        doctor
            .iter()
            .any(|c| c.name == "prefix" && c.detail.contains("removed by configuration"))
    );
}

#[test]
fn rebinding_onto_another_prefix_is_an_error_naming_both() {
    let a = prefixed("alpha", &[("commands", ">")]);
    let b = prefixed("beta", &[("files", "/")]);
    let err = registry(&[&a, &b])
        .unwrap()
        .rebind_prefixes([("files".to_string(), Some(">".to_string()))])
        .err()
        .unwrap();
    assert!(
        err.contains("prefix '>'") && err.contains("alpha") && err.contains("beta"),
        "{err}"
    );
}

#[test]
fn rebinding_an_unknown_name_says_what_is_known() {
    let a = prefixed("alpha", &[("commands", ">")]);
    let err = registry(&[&a])
        .unwrap()
        .rebind_prefixes([("comands".to_string(), Some("!".to_string()))])
        .err()
        .unwrap();
    assert!(
        err.contains("no prefix named 'comands'") && err.contains("commands"),
        "{err}"
    );
    let none = Registry::new()
        .rebind_prefixes([("x".to_string(), None)])
        .err()
        .unwrap();
    assert!(none.contains("known: none"), "{none}");
}

// ---- context

struct Echo;

struct Records(Arc<Mutex<Vec<Context>>>);

impl Adapter for Echo {
    fn name(&self) -> &str {
        "echo"
    }
    fn actions(&self, _: &Item) -> Vec<Action> {
        vec![Action::new("go", "Go").as_default()]
    }
}

impl Integrator for Records {
    fn name(&self) -> &str {
        "records"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(&self, _: &Item, _: &Action, context: &Context) -> Result<Outcome, String> {
        self.0.lock().unwrap().push(context.clone());
        Ok(Outcome::Done)
    }
}

fn recording() -> (Registry, Arc<Mutex<Vec<Context>>>) {
    let seen = Arc::new(Mutex::default());
    let p = prefixed("cmds", &[("commands", ">")]);
    let registry = registry(&[&p])
        .unwrap()
        .adapter(Arc::new(Echo))
        .integrator(Arc::new(Records(Arc::clone(&seen))));
    (registry, seen)
}

#[test]
fn the_context_reaches_the_integrator_and_an_absent_one_is_empty() {
    let (r, seen) = recording();
    let engine = Engine::new(r);
    let ctx = Context {
        env: Some(BTreeMap::from([("A".to_string(), "1".to_string())])),
        cwd: Some("/tmp".into()),
    };
    engine.act("cmds:scope", None, &ctx).unwrap();
    engine.act("cmds:scope", None, &Context::default()).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], ctx);
    assert_eq!(seen[0].var("A"), Some("1"));
    assert_eq!(seen[1], Context::default());
    assert_eq!(seen[1].var("A"), None);
}

fn serve(registry: Registry) -> (tempfile::TempDir, Client) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    std::thread::spawn(move || server::serve(registry, info, listener));
    let mut c = Client::connect(&run_dir.join(server::SOCKET_NAME)).unwrap();
    c.hello("test", "test").unwrap();
    (dir, c)
}

#[test]
fn over_the_wire_a_prefixed_query_reports_its_scope_and_an_act_carries_its_context() {
    let (r, seen) = recording();
    let (_dir, mut client) = serve(r);

    let result = client.query(">hello").unwrap();
    assert_eq!(result.items[0].label, "hello");
    let scope = result.scope.expect("the final message names the scope");
    assert_eq!(
        (scope.id.as_str(), scope.label.as_str()),
        ("cmds:scope", "cmds scope")
    );
    assert!(client.query("hello").unwrap().scope.is_none());

    let ctx = Context {
        env: Some(BTreeMap::from([("WHERE".to_string(), "here".to_string())])),
        cwd: Some("/".into()),
    };
    client
        .act_in("cmds:scope", None, Some(ctx.clone()))
        .unwrap()
        .unwrap();
    client.act("cmds:scope", None).unwrap().unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], ctx);
    assert_eq!(seen[1], Context::default(), "an old client sends none");
}

#[test]
fn an_act_with_no_context_field_and_a_result_with_no_scope_field_still_parse() {
    use manifold_core::protocol::{Request, Response};
    let a: Request = serde_json::from_str(r#"{"type":"act","id":1,"item":"x"}"#).unwrap();
    assert!(matches!(a, Request::Act { context: None, .. }));
    let r: Response = serde_json::from_str(
        r#"{"type":"results","gen":1,"items":[],"partial":false,"done":true}"#,
    )
    .unwrap();
    assert!(matches!(r, Response::Results { scope: None, .. }));
}
