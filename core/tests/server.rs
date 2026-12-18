//! End-to-end tests of the core over a real socket, using fake components
//! defined here. The core itself knows none of them.

use manifold_core::model::{Action, Context, Item};
use manifold_core::protocol::{CheckState, PROTOCOL, Request, Response};
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Adapter, Cancel, Client, Integrator, Outcome, Provider, Query, Registry, Sink,
};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn start(registry: Registry) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    std::thread::spawn(move || server::serve(registry, info, listener));
    let socket = run_dir.join(server::SOCKET_NAME);
    (dir, socket)
}

fn client(socket: &std::path::Path) -> Client {
    let mut c = Client::connect(socket).unwrap();
    c.hello("test", "test").unwrap();
    c
}

/// A provider whose behaviour is chosen by the query text:
/// "wait" answers after 300ms, "slow" never answers until cancelled,
/// anything else answers at once with one item labelled by the text.
struct Fake;

impl Provider for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    fn query(&self, q: &Query, cancel: &Cancel, sink: &mut Sink) {
        let wait = match q.text.as_str() {
            "slow" => Duration::from_secs(10),
            "wait" => Duration::from_millis(300),
            _ => Duration::ZERO,
        };
        let start = std::time::Instant::now();
        while start.elapsed() < wait {
            if cancel.is_cancelled() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        sink.emit(vec![Item::new(
            q.text.clone(),
            "test",
            "thing",
            q.text.clone(),
        )]);
        if q.text == "partial" {
            sink.mark_partial();
        }
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        Some(Item::new(id, "test", "thing", id))
    }
}

struct Greets;

impl Adapter for Greets {
    fn name(&self) -> &str {
        "greets"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        // Offered by type, not by provider.
        if item.kind == "thing" {
            vec![Action::new("greet", "Greet").as_default()]
        } else {
            vec![]
        }
    }
}

#[derive(Default)]
struct Greeter {
    available: bool,
    log: Mutex<Vec<String>>,
}

struct GreeterHandle(Arc<Greeter>);

impl Integrator for GreeterHandle {
    fn name(&self) -> &str {
        "greeter"
    }

    fn can_run(&self, _: &Item, action: &Action) -> bool {
        self.0.available && action.id == "greet"
    }

    fn run(&self, item: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        self.0.log.lock().unwrap().push(item.id.clone());
        Ok(Outcome::Done)
    }
}

#[test]
fn daemon_with_no_domains_answers_a_query_with_an_empty_result() {
    let (_dir, socket) = start(Registry::new());
    let mut c = Client::connect(&socket).unwrap();
    let hello = c.hello("test", "test").unwrap();
    assert_eq!(hello.protocol, PROTOCOL);
    assert!(hello.pid.is_some());

    let result = c.query("anything").unwrap();
    assert!(result.items.is_empty());
    assert!(!result.partial);

    let status = c.status().unwrap();
    assert!(status.components.is_empty());
    let checks = c.doctor().unwrap();
    let domains = checks.iter().find(|c| c.name == "domains").unwrap();
    assert_eq!(domains.state, CheckState::Missing);
    assert_eq!(domains.detail, "no domains loaded");
}

#[test]
fn requests_before_hello_are_refused() {
    let (_dir, socket) = start(Registry::new());
    let mut c = Client::connect(&socket).unwrap();
    c.send(&Request::Status { id: 9 }).unwrap();
    assert!(matches!(c.recv().unwrap(), Response::Error { .. }));
}

#[test]
fn socket_is_private() {
    let (dir, socket) = start(Registry::new());
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(&dir.path().join("manifold")), 0o700);
}

#[test]
fn a_newer_query_cancels_the_older_one() {
    let (_dir, socket) = start(Registry::new().provider(Arc::new(Fake)).unwrap());
    let mut c = client(&socket);
    let slow = c.start_query("slow").unwrap();
    let fast = c.start_query("fast").unwrap();
    let mut seen = Vec::new();
    loop {
        match c.recv().unwrap() {
            Response::Results {
                generation,
                items,
                done,
                ..
            } => {
                seen.push((generation, items.map_or(0, |i| i.len())));
                if generation == fast && done {
                    break;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(
        seen.iter().all(|(g, _)| *g != slow),
        "stale results: {seen:?}"
    );
    assert!(seen.contains(&(fast, 1)));
}

#[test]
fn old_generations_are_refused() {
    let (_dir, socket) = start(Registry::new());
    let mut c = client(&socket);
    for text in ["a", "b"] {
        c.send(&Request::Query {
            generation: 5,
            text: text.into(),
            domain: None,
            scope: None,
            explain: false,
        })
        .unwrap();
    }
    let (mut saw_error, mut saw_done) = (false, false);
    while !(saw_error && saw_done) {
        match c.recv().unwrap() {
            Response::Error { generation, .. } => {
                assert_eq!(generation, Some(5));
                saw_error = true;
            }
            Response::Results { done: true, .. } => saw_done = true,
            _ => {}
        }
    }
}

#[test]
fn clients_do_not_affect_each_other() {
    let (_dir, socket) = start(Registry::new().provider(Arc::new(Fake)).unwrap());
    let mut a = client(&socket);
    let mut b = client(&socket);
    // Both use generation 1. B's query must not cancel A's.
    let a_gen = a.start_query("wait").unwrap();
    let b_result = b.query("fast").unwrap();
    assert_eq!(b_result.items.len(), 1);
    let mut got_item = false;
    loop {
        if let Response::Results {
            generation,
            items,
            done,
            ..
        } = a.recv().unwrap()
            && generation == a_gen
        {
            got_item |= items.is_some_and(|i| !i.is_empty());
            if done {
                break;
            }
        }
    }
    assert!(got_item, "A's query was cancelled by B's");
}

#[test]
fn partial_flag_reaches_the_client() {
    let (_dir, socket) = start(Registry::new().provider(Arc::new(Fake)).unwrap());
    let mut c = client(&socket);
    let r = c.query("partial").unwrap();
    assert!(r.partial);
    assert_eq!(r.items.len(), 1);
}

#[test]
fn actions_need_an_adapter_and_an_integrator_that_can_run_them() {
    let working = Arc::new(Greeter {
        available: true,
        ..Default::default()
    });
    let broken = Arc::new(Greeter::default());

    // Adapter and integrator present: the action is offered and runs.
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Fake))
            .unwrap()
            .adapter(Arc::new(Greets))
            .integrator(Arc::new(GreeterHandle(Arc::clone(&working)))),
    );
    let mut c = client(&socket);
    let r = c.query("hello").unwrap();
    assert_eq!(
        r.items[0].actions,
        vec![Action::new("greet", "Greet").as_default()]
    );
    c.act("hello", None).unwrap().unwrap();
    c.act("hello", Some("greet")).unwrap().unwrap();
    assert_eq!(working.log.lock().unwrap().len(), 2);
    let err = c.act("hello", Some("nope")).unwrap().unwrap_err();
    assert!(err.contains("no action 'nope'"), "{err}");

    // Integrator cannot run: the action quietly disappears.
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Fake))
            .unwrap()
            .adapter(Arc::new(Greets))
            .integrator(Arc::new(GreeterHandle(broken))),
    );
    let mut c = client(&socket);
    assert!(c.query("hello").unwrap().items[0].actions.is_empty());
    assert!(c.act("hello", None).unwrap().is_err());
}

#[test]
fn shutdown_stops_the_server_and_removes_the_socket() {
    let (_dir, socket) = start(Registry::new());
    let mut c = client(&socket);
    c.shutdown().unwrap();
    for _ in 0..100 {
        if !socket.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("socket still there after shutdown");
}

/// Two equal matches and a better one (the name starts with the query), in
/// the "alpha" domain only.
struct Ranked;

impl Provider for Ranked {
    fn name(&self) -> &str {
        "ranked"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == "alpha"
    }

    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        let item = |id: &str, label: &str| Item::new(id, "alpha", "thing", label);
        sink.emit(vec![item("a", "ax"), item("b", "bx"), item("c", "xc")]);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        Some(Item::new(id, "alpha", "thing", id))
    }
}

fn labels(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.label.as_str()).collect()
}

#[test]
fn results_are_ordered_by_score_then_by_how_much_you_use_them() {
    let greeter = Arc::new(Greeter {
        available: true,
        ..Default::default()
    });
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Ranked))
            .unwrap()
            .adapter(Arc::new(Greets))
            .integrator(Arc::new(GreeterHandle(greeter))),
    );
    let mut c = client(&socket);
    // The better class first; equal matches tie-break on name.
    assert_eq!(labels(&c.query("x").unwrap().items), ["xc", "ax", "bx"]);
    // Using "bx" lifts it above "ax", but never above a better class.
    c.act("b", None).unwrap().unwrap();
    assert_eq!(labels(&c.query("x").unwrap().items), ["xc", "bx", "ax"]);
    // A failed action does not count as use.
    c.act("a", Some("nope")).unwrap().unwrap_err();
    assert_eq!(labels(&c.query("x").unwrap().items), ["xc", "bx", "ax"]);
}

#[test]
fn a_domain_limited_query_only_asks_providers_that_serve_it() {
    let (_d, socket) = start(Registry::new().provider(Arc::new(Ranked)).unwrap());
    let mut c = client(&socket);
    assert_eq!(c.query_in(Some("alpha"), "x").unwrap().items.len(), 3);
    assert!(c.query_in(Some("beta"), "x").unwrap().items.is_empty());
    assert_eq!(c.query_in(None, "x").unwrap().items.len(), 3);
}

/// A tiny tree in the "tree" domain: root has a folder `sub` (holding `g`)
/// and a file `f`.
struct Tree;

impl Tree {
    fn item(id: &str) -> Item {
        let kind = if id.ends_with("sub") || id == "root" {
            "folder"
        } else {
            "file"
        };
        let label = id.rsplit('/').next().unwrap();
        Item::new(id, "tree", kind, label)
    }
}

impl Provider for Tree {
    fn name(&self) -> &str {
        "tree"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == "tree"
    }

    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        let children: &[&str] = match q.scope.as_deref() {
            Some("root") => &["root/f", "root/sub"],
            Some("root/sub") => &["root/sub/g"],
            _ => &[],
        };
        sink.emit(children.iter().map(|c| Tree::item(c)).collect());
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        ["root", "root/f", "root/sub", "root/sub/g"]
            .contains(&id)
            .then(|| Tree::item(id))
    }

    fn parent(&self, id: &str) -> Option<String> {
        id.rsplit_once('/').map(|(p, _)| p.to_string())
    }
}

/// Counts how often it is asked, to prove scoped queries skip it.
struct Bystander(Arc<std::sync::atomic::AtomicUsize>);

impl Provider for Bystander {
    fn name(&self) -> &str {
        "bystander"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == "other"
    }

    fn query(&self, _: &Query, _: &Cancel, _: &mut Sink) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn resolve(&self, _: &str) -> Option<Item> {
        None
    }
}

struct Entering;

impl Adapter for Entering {
    fn name(&self) -> &str {
        "entering"
    }

    fn actions(&self, item: &Item) -> Vec<Action> {
        if item.kind == "folder" {
            vec![
                Action::new("enter", "Enter").as_default(),
                Action::new("peek", "Peek").not_a_use(),
            ]
        } else {
            vec![]
        }
    }
}

struct Navigator;

impl Integrator for Navigator {
    fn name(&self) -> &str {
        "navigator"
    }

    fn can_run(&self, _: &Item, action: &Action) -> bool {
        action.id == "enter" || action.id == "peek"
    }

    fn run(&self, item: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        Ok(Outcome::Browse(item.id.clone()))
    }
}

#[test]
fn a_scoped_query_lists_inside_an_item_and_reports_its_parent() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Bystander(Arc::clone(&calls))))
            .unwrap()
            .provider(Arc::new(Tree))
            .unwrap()
            .adapter(Arc::new(Entering))
            .integrator(Arc::new(Navigator)),
    );
    let mut c = client(&socket);

    let top = c.query_with(None, Some("root"), "").unwrap();
    assert_eq!(labels(&top.items), ["f", "sub"]);
    assert_eq!(top.parent, None, "root has no parent");
    // Only folders can be entered.
    assert!(top.items[0].actions.is_empty());
    assert_eq!(
        top.items[1].actions[0],
        Action::new("enter", "Enter").as_default()
    );

    let inner = c.query_with(None, Some("root/sub"), "").unwrap();
    assert_eq!(labels(&inner.items), ["g"]);
    assert_eq!(inner.parent.as_deref(), Some("root"));

    // The provider for another domain was never asked; an unknown scope is an
    // error naming it, not an empty answer.
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let none = c.query_with(None, Some("nowhere"), "").unwrap_err();
    assert!(
        none.to_string().contains("unknown scope 'nowhere'"),
        "{none}"
    );
}

#[test]
fn entering_a_folder_says_where_to_browse_and_counts_as_use_but_an_action_can_say_it_does_not() {
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Tree))
            .unwrap()
            .adapter(Arc::new(Entering))
            .integrator(Arc::new(Navigator)),
    );
    let mut c = client(&socket);
    let list = |c: &mut Client| {
        labels(&c.query_with(None, Some("root"), "").unwrap().items)
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let browse = c.act("root/sub", Some("peek")).unwrap().unwrap();
    assert_eq!(browse.as_deref(), Some("root/sub"));
    // "f" and "sub" tie, so label order puts f first. An action that says it
    // is not a use leaves it so.
    assert_eq!(list(&mut c), ["f", "sub"]);
    // Entering is a use, whatever the outcome (here: browse): "sub" rises.
    let browse = c.act("root/sub", None).unwrap().unwrap();
    assert_eq!(browse.as_deref(), Some("root/sub"));
    assert_eq!(list(&mut c), ["sub", "f"]);
}

#[test]
fn a_results_message_carries_the_whole_list_with_ranks_and_the_end_adds_none() {
    let (_dir, socket) = start(Registry::new().provider(Arc::new(Fake)).unwrap());
    let mut c = client(&socket);
    c.set_explain(true);
    let generation = c.start_query("fast").unwrap();
    let (mut lists, mut ended) = (0, false);
    while !ended {
        if let Response::Results {
            generation: g,
            items,
            ranks,
            done,
            ..
        } = c.recv().unwrap()
            && g == generation
        {
            match items {
                Some(items) => {
                    lists += 1;
                    assert_eq!(items.len(), ranks.len(), "ranks run with the items");
                    assert!(!ranks[0].parts.is_empty(), "explain asked for the parts");
                }
                None => assert!(ranks.is_empty()),
            }
            if done {
                // One list came before the end; the end itself carries none.
                assert_eq!(lists, 1);
                ended = true;
            }
        }
    }
}
