//! Two rules about the daemon's own shape, tested with fake providers:
//! an id belongs to exactly one provider, and `reload` swaps the whole setup
//! atomically (a bad one changes nothing but what `doctor` says).

use manifold_core::model::{Action, Item};
use manifold_core::protocol::CheckState;
use manifold_core::server::{self, Reload, ServerInfo};
use manifold_core::{
    Adapter, Cancel, Client, Integrator, Outcome, Provider, Query, Registry, Sink,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A provider with a name, items it lists and claims up front, and ids it
/// merely recognises when asked (like a file provider that checks the disk).
struct Lists {
    name: &'static str,
    items: Vec<&'static str>,
    recognises: Vec<&'static str>,
}

fn lists(name: &'static str, items: &[&'static str]) -> Arc<Lists> {
    Arc::new(Lists {
        name,
        items: items.to_vec(),
        recognises: vec![],
    })
}

fn recognises(name: &'static str, ids: &[&'static str]) -> Arc<Lists> {
    Arc::new(Lists {
        name,
        items: vec![],
        recognises: ids.to_vec(),
    })
}

impl Provider for Lists {
    fn name(&self) -> &str {
        self.name
    }

    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.emit(self.items.iter().map(|i| thing(i)).collect());
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        (self.items.contains(&id) || self.recognises.contains(&id)).then(|| thing(id))
    }

    fn claimed_ids(&self) -> Vec<String> {
        self.items.iter().map(|i| i.to_string()).collect()
    }
}

fn thing(id: &str) -> Item {
    Item::new(id, "test", "thing", id)
}

fn refused(result: Result<Registry, String>) -> String {
    match result {
        Ok(_) => panic!("the registration should have been refused"),
        Err(e) => e,
    }
}

#[test]
fn two_providers_claiming_one_id_is_refused_naming_both() {
    let first = Registry::new()
        .provider(lists("alpha", &["x", "y"]))
        .unwrap();
    let e = refused(first.provider(lists("beta", &["z", "x"])));
    assert!(
        e.contains("'x'") && e.contains("'alpha'") && e.contains("'beta'"),
        "{e}"
    );
}

#[test]
fn a_claim_clashes_with_an_id_another_provider_recognises_in_either_order() {
    // Registered first: a provider that only recognises ids when asked.
    let r = Registry::new()
        .provider(recognises("disk", &["x"]))
        .unwrap();
    let e = refused(r.provider(lists("script", &["x"])));
    assert!(e.contains("'disk'") && e.contains("'script'"), "{e}");
    // Registered second: the same clash found the other way round.
    let r = Registry::new().provider(lists("script", &["x"])).unwrap();
    let e = refused(r.provider(recognises("disk", &["x"])));
    assert!(e.contains("'script'") && e.contains("'disk'"), "{e}");
}

#[test]
fn one_provider_claiming_an_id_twice_is_refused() {
    let e = refused(Registry::new().provider(lists("script", &["a", "b", "a"])));
    assert!(
        e.contains("'a'") && e.contains("twice") && e.contains("'script'"),
        "{e}"
    );
}

#[test]
fn distinct_ids_register_fine() {
    let r = Registry::new()
        .provider(lists("alpha", &["a"]))
        .unwrap()
        .provider(lists("beta", &["b"]))
        .unwrap()
        .provider(recognises("disk", &["/somewhere"]))
        .unwrap();
    drop(r);
}

struct Greets;

impl Adapter for Greets {
    fn name(&self) -> &str {
        "greets"
    }

    fn actions(&self, _: &Item) -> Vec<Action> {
        vec![Action::new("greet", "Greet")]
    }
}

struct Always;

impl Integrator for Always {
    fn name(&self) -> &str {
        "always"
    }

    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }

    fn run(&self, _: &Item, _: &Action) -> Result<Outcome, String> {
        Ok(Outcome::Done)
    }
}

fn start(registry: Registry, reload: Reload) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        exe_mtime: 1,
    };
    std::thread::spawn(move || server::serve_with(registry, reload, info, listener));
    (dir, run_dir.join(server::SOCKET_NAME))
}

fn client(socket: &std::path::Path) -> Client {
    let mut c = Client::connect(socket).unwrap();
    c.hello("test", 1).unwrap();
    c
}

fn ids(c: &mut Client) -> Vec<String> {
    c.query("")
        .unwrap()
        .items
        .into_iter()
        .map(|i| i.id)
        .collect()
}

#[test]
fn an_id_two_providers_turn_out_to_know_is_an_error_not_first_wins() {
    // Neither claims it up front, so registration cannot tell; the first
    // use does, and says who.
    let registry = Registry::new()
        .provider(recognises("disk", &["x"]))
        .unwrap()
        .provider(recognises("other", &["x"]))
        .unwrap()
        .adapter(Arc::new(Greets))
        .integrator(Arc::new(Always));
    let (_dir, socket) = start(registry, Reload::default());
    let mut c = client(&socket);
    let e = c.act("x", None).unwrap().unwrap_err();
    assert!(
        e.contains("'x'") && e.contains("'disk'") && e.contains("'other'"),
        "{e}"
    );
    // An id only one of them knows is fine.
    let fine = Registry::new()
        .provider(recognises("disk", &["x"]))
        .unwrap()
        .provider(recognises("other", &["y"]))
        .unwrap()
        .adapter(Arc::new(Greets))
        .integrator(Arc::new(Always));
    let (_dir2, socket2) = start(fine, Reload::default());
    assert!(client(&socket2).act("y", None).unwrap().is_ok());
}

#[test]
fn reload_swaps_the_whole_setup() {
    let builds = Arc::new(AtomicUsize::new(0));
    let b = Arc::clone(&builds);
    let rebuild: server::Rebuild = Box::new(move || {
        let n = b.fetch_add(1, Ordering::SeqCst);
        match n {
            0 => Registry::new().provider(lists("v2", &["two"])),
            1 => Err("init.lua:3: something is wrong".into()),
            _ => Registry::new().provider(lists("v3", &["three"])),
        }
    });
    let initial = Registry::new().provider(lists("v1", &["one"])).unwrap();
    let (_dir, socket) = start(
        initial,
        Reload {
            rebuild: Some(rebuild),
            problem: None,
        },
    );
    let mut c = client(&socket);
    assert_eq!(ids(&mut c), ["one"]);

    assert!(c.reload().unwrap().is_ok());
    assert_eq!(
        ids(&mut c),
        ["two"],
        "a new client or the same one sees the new setup"
    );
    assert!(
        c.status()
            .unwrap()
            .components
            .iter()
            .any(|p| p.name == "v2")
    );
    assert!(c.doctor().unwrap().iter().all(|k| k.name != "reload"));

    // A failed reload keeps what is running and says why.
    let e = c.reload().unwrap().unwrap_err();
    assert!(e.contains("something is wrong"), "{e}");
    assert_eq!(ids(&mut c), ["two"]);
    let checks = c.doctor().unwrap();
    let check = checks.iter().find(|k| k.name == "reload").unwrap();
    assert_eq!(check.state, CheckState::Degraded);
    assert!(
        check.detail.contains("something is wrong"),
        "{}",
        check.detail
    );

    // The next good reload clears it.
    assert!(c.reload().unwrap().is_ok());
    assert_eq!(ids(&mut c), ["three"]);
    assert!(c.doctor().unwrap().iter().all(|k| k.name != "reload"));
}

#[test]
fn a_reload_that_clashes_is_refused_like_any_other_bad_setup() {
    let rebuild: server::Rebuild = Box::new(|| {
        Registry::new()
            .provider(lists("alpha", &["x"]))?
            .provider(lists("beta", &["x"]))
    });
    let (_dir, socket) = start(
        Registry::new().provider(lists("v1", &["one"])).unwrap(),
        Reload {
            rebuild: Some(rebuild),
            problem: None,
        },
    );
    let mut c = client(&socket);
    let e = c.reload().unwrap().unwrap_err();
    assert!(e.contains("'alpha'") && e.contains("'beta'"), "{e}");
    assert_eq!(ids(&mut c), ["one"]);
}

#[test]
fn a_start_up_problem_is_reported_until_a_reload_works_and_no_rebuild_means_no_reload() {
    let (_dir, socket) = start(
        Registry::new(),
        Reload {
            rebuild: None,
            problem: Some("init.lua is broken".into()),
        },
    );
    let mut c = client(&socket);
    let checks = c.doctor().unwrap();
    assert!(
        checks
            .iter()
            .any(|k| k.name == "reload" && k.detail.contains("init.lua is broken"))
    );
    let e = c.reload().unwrap().unwrap_err();
    assert!(e.contains("cannot reload"), "{e}");
}

#[test]
fn an_action_carries_its_parameters_on_the_wire() {
    use manifold_core::Param;
    let action = Action::new("edit", "Edit")
        .with_param("argv", Param::List(vec!["nvim".into(), "/x".into()]));
    let json = serde_json::to_value(&action).unwrap();
    assert_eq!(json["params"]["argv"], serde_json::json!(["nvim", "/x"]));
    assert_eq!(serde_json::from_value::<Action>(json).unwrap(), action);
    // No params: the field is absent, so old clients see the old shape.
    let plain = serde_json::to_value(Action::new("a", "A")).unwrap();
    assert!(plain.get("params").is_none());
    let old: Action = serde_json::from_str(r#"{"id":"a","label":"A"}"#).unwrap();
    assert!(old.params.is_empty());
}

struct Offers(Vec<(&'static str, &'static str)>);

impl Adapter for Offers {
    fn name(&self) -> &str {
        "offers"
    }

    fn actions(&self, _: &Item) -> Vec<Action> {
        self.0
            .iter()
            .map(|(id, label)| Action::new(*id, *label))
            .collect()
    }
}

#[test]
fn a_later_adapter_replaces_an_action_in_place_and_adds_new_ones_at_the_end() {
    let registry = Registry::new()
        .provider(lists("p", &["x"]))
        .unwrap()
        .adapter(Arc::new(Offers(vec![("open", "Open"), ("enter", "Enter")])))
        .adapter(Arc::new(Offers(vec![
            ("extra", "Extra"),
            ("open", "Open my way"),
        ])))
        .integrator(Arc::new(Always));
    let (_dir, socket) = start(registry, Reload::default());
    let result = client(&socket).query("").unwrap();
    let actions: Vec<(&str, &str)> = result.items[0]
        .actions
        .iter()
        .map(|a| (a.id.as_str(), a.label.as_str()))
        .collect();
    assert_eq!(
        actions,
        [
            ("open", "Open my way"),
            ("enter", "Enter"),
            ("extra", "Extra")
        ]
    );
}
