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

/// A client that asks for the ranked order: most of these tests are about
/// ranking. The wire default is `stable`; see `stable_is_the_default_...`.
fn client(socket: &std::path::Path) -> Client {
    let mut c = raw_client(socket);
    c.set_order(manifold_core::Order::Ranked);
    c
}

/// A client with the wire's defaults.
fn raw_client(socket: &std::path::Path) -> Client {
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
            relation: None,
            explain: false,
            order: manifold_core::Order::Stable,
            literal: false,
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

/// A provider with a prefix and a standing scope, for the discovery requests.
struct Prompted;

impl Provider for Prompted {
    fn name(&self) -> &str {
        "prompted"
    }

    fn query(&self, _: &Query, _: &Cancel, sink: &mut Sink) {
        sink.emit(vec![Item::new("p:one", "pd", "thing", "one")]);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        match id {
            "p:prompt" => Some(Item::new(id, "pd", "prompt", "Prompt")),
            "p:one" | "p:other" => Some(Item::new(id, "pd", "thing", id)),
            _ => None,
        }
    }

    fn prefixes(&self) -> Vec<manifold_core::Prefix> {
        vec![manifold_core::Prefix::new("run", ">", "p:prompt")]
    }

    fn scopes(&self) -> Vec<Item> {
        vec![
            Item::new("p:prompt", "pd", "prompt", "Prompt"),
            Item::new("p:other", "pd", "thing", "Standing"),
        ]
    }
}

/// A provider with a `>` prefix whose one result is labelled with the text it
/// was asked about, so a test sees what the prefix did to it.
struct Echo;

impl Provider for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn query(&self, q: &Query, _: &Cancel, sink: &mut Sink) {
        sink.emit(vec![Item::new(
            format!("e:{}", q.text),
            "ed",
            "thing",
            q.text.clone(),
        )]);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "e:prompt").then(|| Item::new(id, "ed", "prompt", "Prompt"))
    }

    fn prefixes(&self) -> Vec<manifold_core::Prefix> {
        vec![manifold_core::Prefix::new("run", ">", "e:prompt")]
    }
}

#[test]
fn literal_text_is_matched_as_typed_and_a_prefix_is_expanded_otherwise() {
    let (_d, socket) = start(Registry::new().provider(Arc::new(Echo)).unwrap());
    for order in [manifold_core::Order::Stable, manifold_core::Order::Ranked] {
        let mut c = raw_client(&socket);
        c.set_order(order);
        // Without `literal`: the prefix is expanded into the scope.
        let expanded = c.query(">hi").unwrap();
        assert_eq!(labels(&expanded.items), ["hi"], "{order:?}");
        assert_eq!(expanded.scope.as_ref().unwrap().id, "e:prompt");
        // With it: the characters `>hi`, and no scope.
        c.set_literal(true);
        let literal = c.query(">hi").unwrap();
        assert_eq!(labels(&literal.items), [">hi"], "{order:?}");
        assert!(literal.scope.is_none(), "{:?}", literal.scope);
        // A query that already has a domain never expanded a prefix, so
        // `literal` changes nothing about it.
        let in_domain = c.query_in(Some("ed"), ">hi").unwrap();
        c.set_literal(false);
        let still = c.query_in(Some("ed"), ">hi").unwrap();
        assert_eq!(labels(&in_domain.items), labels(&still.items));
    }
}

#[test]
fn the_wire_default_is_stable_and_ranks_come_only_with_ranked() {
    let (_d, socket) = start(Registry::new().provider(Arc::new(Ranked)).unwrap());
    // A client that says nothing about order gets the stable one: domain,
    // then id (a, b, c), not the ranked order (xc first), and no ranks.
    let mut plain = raw_client(&socket);
    let r = plain.query("x").unwrap();
    assert_eq!(labels(&r.items), ["ax", "bx", "xc"]);
    assert!(r.ranks.is_empty(), "a stable query carries no ranks");
    // The raw wire: a query with no `order` field is stable.
    let q: Request = serde_json::from_str(r#"{"type":"query","gen":1,"text":"x"}"#).unwrap();
    assert!(matches!(
        q,
        Request::Query {
            order: manifold_core::Order::Stable,
            ..
        }
    ));
    // Asked for, the ranked order and its ranks.
    let mut ranked = client(&socket);
    let r = ranked.query("x").unwrap();
    assert_eq!(labels(&r.items), ["xc", "ax", "bx"]);
    assert_eq!(r.ranks.len(), 3);
    // `explain` needs ranks: a stable query that asks is refused, by name.
    plain.set_explain(true);
    let e = plain.query("x").unwrap_err();
    assert!(e.to_string().contains("explain needs order=ranked"), "{e}");
}

#[test]
fn a_stable_query_reads_no_use_and_records_none() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("usage.json");
    let usage = Arc::new(manifold_core::Usage::persistent(file.clone()));
    for _ in 0..5 {
        usage.record("c");
    }
    let before = (
        std::fs::read(&file).unwrap(),
        std::fs::metadata(&file).unwrap().modified().unwrap(),
    );
    let registry = |u: &Arc<manifold_core::Usage>| {
        Registry::new()
            .provider(Arc::new(Ranked))
            .unwrap()
            .usage(Arc::clone(u))
    };
    let engine = manifold_core::engine::Engine::new(registry(&usage));
    let fresh =
        manifold_core::engine::Engine::new(registry(&Arc::new(manifold_core::Usage::in_memory())));
    let run = |engine: &manifold_core::engine::Engine, by| {
        let seen = Mutex::new(Vec::new());
        engine.query_ordered("x", None, None, by, &Cancel::new(), &|s| {
            seen.lock().unwrap().push(s)
        });
        seen.into_inner().unwrap().pop().unwrap()
    };
    let (used, unused) = (
        run(&engine, manifold_core::Order::Stable),
        run(&fresh, manifold_core::Order::Stable),
    );
    // Same order and the same ranks as an engine that has never seen any use.
    assert_eq!(labels_of(&used), labels_of(&unused));
    assert_eq!(used.ranks, unused.ranks, "no use points in a stable rank");
    // The ranked order does read it (that is its point), and the file is untouched by either.
    let ranked_used = run(&engine, manifold_core::Order::Ranked);
    let ranked_unused = run(&fresh, manifold_core::Order::Ranked);
    assert_ne!(ranked_used.ranks, ranked_unused.ranks, "ranked reads use");
    let after = (
        std::fs::read(&file).unwrap(),
        std::fs::metadata(&file).unwrap().modified().unwrap(),
    );
    assert_eq!(before, after, "queries never write the usage file");
}

fn labels_of(s: &manifold_core::engine::Snapshot) -> Vec<&str> {
    s.items.iter().map(|i| i.label.as_str()).collect()
}

#[test]
fn an_item_by_id_the_prefix_table_and_the_scopes_are_requests() {
    let (_d, socket) = start(
        Registry::new()
            .provider(Arc::new(Prompted))
            .unwrap()
            .adapter(Arc::new(Greets)),
    );
    let mut c = raw_client(&socket);
    assert_eq!(c.item("p:one").unwrap().unwrap().label, "p:one");
    assert!(c.item("p:nothing").unwrap().is_none());

    let prefixes = c.prefixes().unwrap();
    assert_eq!(prefixes.len(), 1);
    let p = &prefixes[0];
    assert_eq!(
        (p.name.as_str(), p.text.as_deref(), p.default_text.as_str()),
        ("run", Some(">"), ">")
    );
    assert_eq!(
        (
            p.scope.as_str(),
            p.scope_label.as_deref(),
            p.provider.as_str()
        ),
        ("p:prompt", Some("Prompt"), "prompted")
    );
    assert_eq!((p.source.as_str(), p.removed), ("default", false));

    // Standing scopes and the prefix's scope, once each, with what names them.
    let scopes = c.scopes().unwrap();
    let ids: Vec<_> = scopes.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["p:prompt", "p:other"]);
    assert_eq!(scopes[0].prefixes, [">"]);
    assert!(scopes[1].prefixes.is_empty());
    assert_eq!(
        (
            scopes[0].domain.as_str(),
            scopes[0].kind.as_str(),
            scopes[0].provider.as_str()
        ),
        ("pd", "prompt", "prompted")
    );
}

#[test]
fn a_rebound_or_removed_prefix_says_so_in_the_table() {
    let registry = |changes: Vec<(String, Option<String>)>| {
        Registry::new()
            .provider(Arc::new(Prompted))
            .unwrap()
            .rebind_prefixes(changes)
            .unwrap()
    };
    let rebound =
        manifold_core::engine::Engine::new(registry(vec![("run".into(), Some("!".into()))]))
            .prefix_table();
    assert_eq!(
        (
            rebound[0].text.as_deref(),
            rebound[0].default_text.as_str(),
            rebound[0].source.as_str()
        ),
        (Some("!"), ">", "configured")
    );
    let removed =
        manifold_core::engine::Engine::new(registry(vec![("run".into(), None)])).prefix_table();
    assert_eq!(
        (
            removed[0].text.clone(),
            removed[0].removed,
            removed[0].source.as_str()
        ),
        (None, true, "configured")
    );
}

/// An action that takes a while to finish, and says when it has.
struct Slow(Arc<std::sync::atomic::AtomicBool>);

impl Integrator for Slow {
    fn name(&self) -> &str {
        "slow"
    }
    fn can_run(&self, _: &Item, action: &Action) -> bool {
        action.id == "greet"
    }
    fn run(&self, _: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        std::thread::sleep(Duration::from_millis(400));
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(Outcome::Done)
    }
}

#[test]
fn shutdown_waits_for_an_action_that_was_already_started_and_refuses_new_ones() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let registered = Arc::new(AtomicBool::new(false));
    let registry = Registry::new()
        .provider(Arc::new(Ranked))
        .unwrap()
        .adapter(Arc::new(Greets))
        .integrator(Arc::new(Slow(Arc::clone(&registered))));
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    let server = std::thread::spawn(move || server::serve(registry, info, listener));
    let socket = run_dir.join(server::SOCKET_NAME);

    let mut starter = raw_client(&socket);
    let mut late = raw_client(&socket);
    let mut stopper = raw_client(&socket);
    // The action begins, and the shutdown comes while it is still starting.
    starter
        .send(&Request::Act {
            id: 7,
            item: "a".into(),
            action: None,
            with: None,
            context: None,
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    stopper.shutdown().unwrap();
    // An action asked for after the shutdown began is refused, by name.
    let refused = late.act("b", None).unwrap().unwrap_err();
    assert!(refused.contains("shutting down"), "{refused}");
    // `serve` does not return until the one in flight has finished.
    server.join().unwrap().unwrap();
    assert!(
        registered.load(Ordering::SeqCst),
        "serve returned before the start finished"
    );
    // And its caller can still hear how it went.
    assert!(matches!(
        starter.recv().unwrap(),
        Response::ActResult {
            id: 7,
            ok: true,
            ..
        }
    ));
}
