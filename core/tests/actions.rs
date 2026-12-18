//! How the core combines the actions adapters offer: nothing depends on the
//! order adapters were registered in. Two adapters offering one id is an
//! error unless the later one says it replaces it; the default action is
//! declared, never "the first one".

use manifold_core::engine::Engine;
use manifold_core::protocol::CheckState;
use manifold_core::{
    Action, Adapter, Cancel, Context, Integrator, Item, Outcome, Provider, Query, Registry, Sink,
};
use std::sync::{Arc, Mutex};

struct One;

impl Provider for One {
    fn name(&self) -> &str {
        "one"
    }

    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.emit(vec![thing()]);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "x").then(thing)
    }
}

fn thing() -> Item {
    Item::new("x", "test", "thing", "x")
}

struct Offers(&'static str, Vec<Action>);

impl Adapter for Offers {
    fn name(&self) -> &str {
        self.0
    }

    fn actions(&self, _: &Item) -> Vec<Action> {
        self.1.clone()
    }
}

/// Runs anything and remembers which action it was asked to run.
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

struct LogIntegrator(Arc<Log>);

impl Integrator for LogIntegrator {
    fn name(&self) -> &str {
        "log"
    }

    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }

    fn run(&self, _: &Item, action: &Action, _: &Context) -> Result<Outcome, String> {
        self.0.0.lock().unwrap().push(action.id.clone());
        Ok(Outcome::Done)
    }
}

fn a(id: &str) -> Action {
    Action::new(id, id)
}

/// An engine with these adapters registered in this order.
fn build(adapters: Vec<Offers>) -> (Engine, Arc<Log>) {
    let log = Arc::new(Log::default());
    let mut registry = Registry::new().provider(Arc::new(One)).unwrap();
    for adapter in adapters {
        registry = registry.adapter(Arc::new(adapter));
    }
    let registry = registry.integrator(Arc::new(LogIntegrator(Arc::clone(&log))));
    (Engine::new(registry), log)
}

fn offered(engine: &Engine) -> Result<Vec<(String, bool)>, String> {
    let mut item = thing();
    engine.decorate(&mut item)?;
    Ok(item
        .actions
        .into_iter()
        .map(|x| (x.id, x.default))
        .collect())
}

/// Run `make` with the adapters in both orders.
fn both_orders(
    make: impl Fn() -> (Offers, Offers),
    check: impl Fn(Result<Vec<(String, bool)>, String>, bool),
) {
    let (x, y) = make();
    check(offered(&build(vec![x, y]).0), false);
    let (x, y) = make();
    check(offered(&build(vec![y, x]).0), true);
}

fn ids(list: &[(String, bool)]) -> Vec<&str> {
    let mut v: Vec<&str> = list.iter().map(|(i, _)| i.as_str()).collect();
    v.sort();
    v
}

#[test]
fn the_same_id_from_two_adapters_is_an_error_naming_both_in_either_order() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("open").as_default()]),
                Offers("script", vec![a("open")]),
            )
        },
        |result, _| {
            let e = result.unwrap_err();
            assert!(
                e.contains("'open'") && e.contains("'domain'") && e.contains("'script'"),
                "{e}"
            );
        },
    );
}

#[test]
fn a_clash_leaves_the_item_without_actions_and_doctor_says_why() {
    let (engine, log) = build(vec![
        Offers("domain", vec![a("open").as_default()]),
        Offers("script", vec![a("open")]),
    ]);
    let mut seen = Vec::new();
    engine.query("", None, None, &Cancel::new(), &mut |items| {
        seen.extend(items)
    });
    assert!(seen[0].actions.is_empty());
    let e = engine.act("x", None, &Default::default()).unwrap_err();
    assert!(e.contains("'domain'") && e.contains("'script'"), "{e}");
    assert!(log.0.lock().unwrap().is_empty(), "nothing ran");
    let check = engine
        .doctor()
        .into_iter()
        .find(|c| c.name == "actions")
        .unwrap();
    assert_eq!(check.state, CheckState::Degraded);
    assert!(check.detail.contains("'script'"), "{}", check.detail);
}

#[test]
fn a_declared_replacement_takes_the_place_and_the_default_of_what_it_replaces() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("enter"), a("open").as_default()]),
                Offers("script", vec![a("open-mine").replacing("open")]),
            )
        },
        |result, _| {
            let list = result.unwrap();
            assert_eq!(ids(&list), ["enter", "open-mine"]);
            let default: Vec<_> = list.iter().filter(|(_, d)| *d).collect();
            assert_eq!(default, [&("open-mine".to_string(), true)], "inherited");
        },
    );
}

#[test]
fn a_replacement_may_keep_the_id_it_replaces() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("open").as_default()]),
                Offers("script", vec![a("open").replacing("open")]),
            )
        },
        |result, _| assert_eq!(result.unwrap(), [("open".to_string(), true)]),
    );
}

#[test]
fn replacing_something_not_offered_just_adds_the_action() {
    let (engine, _) = build(vec![
        Offers("domain", vec![a("enter").as_default()]),
        Offers("script", vec![a("mine").replacing("open")]),
    ]);
    assert_eq!(ids(&offered(&engine).unwrap()), ["enter", "mine"]);
}

#[test]
fn two_actions_replacing_one_are_an_error() {
    let (engine, _) = build(vec![
        Offers("domain", vec![a("open").as_default()]),
        Offers("s1", vec![a("p").replacing("open")]),
        Offers("s2", vec![a("q").replacing("open")]),
    ]);
    let e = offered(&engine).unwrap_err();
    assert!(
        e.contains("'s1'") && e.contains("'s2'") && e.contains("'open'"),
        "{e}"
    );
}

#[test]
fn an_action_replacing_only_itself_is_a_named_error() {
    let (engine, _) = build(vec![Offers("script", vec![a("open").replacing("open")])]);
    let e = offered(&engine).unwrap_err();
    assert!(
        e.contains("'open'") && e.contains("'script'") && e.contains("replaces itself"),
        "{e}"
    );
}

#[test]
fn two_actions_replacing_each_other_are_a_named_error_in_either_order() {
    both_orders(
        || {
            (
                Offers("s1", vec![a("p").replacing("q")]),
                Offers("s2", vec![a("q").replacing("p")]),
            )
        },
        |result, _| {
            let e = result.unwrap_err();
            assert!(
                e.contains("'p'")
                    && e.contains("'q'")
                    && e.contains("'s1'")
                    && e.contains("'s2'")
                    && e.contains("replace each other"),
                "{e}"
            );
        },
    );
}

#[test]
fn a_chain_of_replacements_is_a_named_error_and_drops_nothing_silently() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("open").as_default()]),
                Offers(
                    "script",
                    vec![a("mine").replacing("open"), a("yours").replacing("mine")],
                ),
            )
        },
        |result, _| {
            let e = result.unwrap_err();
            assert!(
                e.contains("'yours'")
                    && e.contains("'mine'")
                    && e.contains("'open'")
                    && e.contains("cannot be replaced"),
                "{e}"
            );
        },
    );
}

/// The bug found in milestone 4: an adapter registered first (the user's)
/// became the default for every item.
#[test]
fn the_default_is_declared_so_registration_order_cannot_change_it() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("open").as_default(), a("enter")]),
                Offers("script", vec![a("edit")]),
            )
        },
        |result, _| {
            let list = result.unwrap();
            assert_eq!(ids(&list), ["edit", "enter", "open"]);
            let default: Vec<_> = list
                .iter()
                .filter(|(_, d)| *d)
                .map(|(i, _)| i.as_str())
                .collect();
            assert_eq!(default, ["open"]);
        },
    );
    // And `act` with no action named runs that one, whichever came first.
    for first_script in [true, false] {
        let domain = Offers("domain", vec![a("open").as_default()]);
        let script = Offers("script", vec![a("edit")]);
        let (engine, log) = build(if first_script {
            vec![script, domain]
        } else {
            vec![domain, script]
        });
        engine.act("x", None, &Default::default()).unwrap();
        assert_eq!(*log.0.lock().unwrap(), ["open"]);
    }
}

#[test]
fn two_defaults_are_an_error_naming_both_adapters() {
    both_orders(
        || {
            (
                Offers("domain", vec![a("open").as_default()]),
                Offers("script", vec![a("edit").as_default()]),
            )
        },
        |result, _| {
            let e = result.unwrap_err();
            assert!(
                e.contains("two default") && e.contains("'domain'") && e.contains("'script'"),
                "{e}"
            );
        },
    );
    // Replacing the default and saying default is one default, not two.
    let (engine, _) = build(vec![
        Offers("domain", vec![a("open").as_default(), a("enter")]),
        Offers("script", vec![a("edit").replacing("open").as_default()]),
    ]);
    assert_eq!(
        offered(&engine).unwrap().iter().filter(|(_, d)| *d).count(),
        1
    );
    // A script default that replaces a non-default is a second default.
    let (engine, _) = build(vec![
        Offers("domain", vec![a("open").as_default(), a("enter")]),
        Offers("script", vec![a("edit").replacing("enter").as_default()]),
    ]);
    assert!(offered(&engine).unwrap_err().contains("two default"));
}

#[test]
fn no_default_means_naming_an_action_is_required() {
    let (engine, log) = build(vec![Offers("domain", vec![a("open"), a("enter")])]);
    let e = engine.act("x", None, &Default::default()).unwrap_err();
    assert!(
        e.contains("no default action") && e.contains("open") && e.contains("enter"),
        "{e}"
    );
    engine.act("x", Some("enter"), &Default::default()).unwrap();
    assert_eq!(*log.0.lock().unwrap(), ["enter"]);
}

// ---- defaults chosen by configuration

fn with_override(adapters: Vec<Offers>, domain: &str, kind: &str, action: &str) -> Engine {
    let log = Arc::new(Log::default());
    let mut registry = Registry::new().provider(Arc::new(One)).unwrap();
    for adapter in adapters {
        registry = registry.adapter(Arc::new(adapter));
    }
    registry = registry
        .integrator(Arc::new(LogIntegrator(log)))
        .default_override(domain, kind, action)
        .unwrap();
    Engine::new(registry)
}

fn defaults(engine: &Engine) -> Vec<String> {
    offered(engine)
        .unwrap()
        .into_iter()
        .filter(|(_, d)| *d)
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn a_configured_default_wins_over_the_declared_one_in_either_order() {
    for flip in [false, true] {
        let mut adapters = vec![
            Offers("domain", vec![a("open").as_default(), a("enter")]),
            Offers("script", vec![a("edit")]),
        ];
        if flip {
            adapters.reverse();
        }
        let engine = with_override(adapters, "test", "thing", "enter");
        assert_eq!(defaults(&engine), ["enter"], "flip={flip}");
    }
}

#[test]
fn a_configured_default_settles_two_adapters_that_both_declared_one() {
    let engine = with_override(
        vec![
            Offers("domain", vec![a("open").as_default()]),
            Offers("script", vec![a("edit").as_default()]),
        ],
        "test",
        "thing",
        "edit",
    );
    assert_eq!(defaults(&engine), ["edit"]);
}

#[test]
fn an_override_for_an_action_the_item_does_not_offer_or_another_kind_changes_nothing() {
    let adapters = || vec![Offers("domain", vec![a("open").as_default(), a("enter")])];
    let missing = with_override(adapters(), "test", "thing", "absent");
    assert_eq!(defaults(&missing), ["open"]);
    let other_kind = with_override(adapters(), "test", "other", "enter");
    assert_eq!(defaults(&other_kind), ["open"]);
    let other_domain = with_override(adapters(), "elsewhere", "thing", "enter");
    assert_eq!(defaults(&other_domain), ["open"]);
}

#[test]
fn setting_a_default_twice_for_one_kind_is_an_error_naming_both_and_doctor_lists_them() {
    let err = Registry::new()
        .default_override("d", "t", "one")
        .unwrap()
        .default_override("d", "t", "two")
        .err()
        .unwrap();
    assert!(
        err.contains("d/t") && err.contains("'one'") && err.contains("'two'"),
        "{err}"
    );

    let engine = with_override(
        vec![Offers("domain", vec![a("open")])],
        "test",
        "thing",
        "open",
    );
    let line = engine
        .doctor()
        .into_iter()
        .find(|c| c.name == "default action")
        .expect("doctor lists the override");
    assert_eq!(line.state, CheckState::Ok);
    assert_eq!(line.detail, "test/thing: 'open' (set by configuration)");
}
