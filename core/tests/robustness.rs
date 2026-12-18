//! Saved state survives concurrent acts, a bad scope is an error and not an
//! empty answer, and a client never waits forever in silence.

use manifold_core::engine::Engine;
use manifold_core::model::{Action, Context, Item};
use manifold_core::protocol::{CheckState, Response};
use manifold_core::server::{self, ServerInfo};
use manifold_core::{
    Adapter, Cancel, Client, Integrator, Outcome, Prefix, Provider, Query, Registry, Sink, Usage,
};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Things;

impl Provider for Things {
    fn name(&self) -> &str {
        "things"
    }
    fn query(&self, q: &Query, cancel: &Cancel, sink: &mut Sink) {
        // "slow" takes 2.5 s and says nothing meanwhile (the core's heartbeat
        // is what keeps the client from timing out).
        if q.text == "slow" {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(2500) {
                if cancel.is_cancelled() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        sink.emit(vec![Item::new("t", "things", "thing", q.text.clone())]);
    }
    fn resolve(&self, id: &str) -> Option<Item> {
        (id == "t").then(|| Item::new("t", "things", "thing", "t"))
    }
    fn prefixes(&self) -> Vec<Prefix> {
        vec![Prefix::new("broken", "~", "gone-item")]
    }
}

struct Go;
impl Adapter for Go {
    fn name(&self) -> &str {
        "go"
    }
    fn actions(&self, _: &Item) -> Vec<Action> {
        vec![Action::new("go", "Go").as_default()]
    }
}

struct Does;
impl Integrator for Does {
    fn name(&self) -> &str {
        "does"
    }
    fn can_run(&self, _: &Item, _: &Action) -> bool {
        true
    }
    fn run(&self, _: &Item, _: &Action, _: &Context) -> Result<Outcome, String> {
        Ok(Outcome::Done)
    }
}

fn registry(usage: Arc<Usage>) -> Registry {
    Registry::new()
        .usage(usage)
        .provider(Arc::new(Things))
        .unwrap()
        .adapter(Arc::new(Go))
        .integrator(Arc::new(Does))
}

// ---- persisted state

#[test]
fn concurrent_acts_lose_no_counts_and_leave_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state/usage.json");
    let usage = Arc::new(Usage::persistent(path.clone()));
    let engine = Arc::new(Engine::new(registry(Arc::clone(&usage))));
    let threads: Vec<_> = (0..32)
        .map(|_| {
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || {
                for _ in 0..40 {
                    engine.act("t", None, &Context::default()).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(
        usage.diagnose().state,
        CheckState::Ok,
        "{}",
        usage.diagnose().detail
    );
    // Every use was kept (decay over a few seconds is far below one use).
    let kept = Usage::persistent(path.clone()).frecency("t");
    assert!((kept - 1280.0).abs() < 1.0, "{kept}");
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        leftovers,
        ["usage.json"],
        "no temporary file is left behind"
    );
}

#[test]
fn concurrent_atomic_writes_never_leave_a_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = Arc::new(dir.path().join("a.json"));
    let writers: Vec<_> = (0..8u8)
        .map(|n| {
            let path = Arc::clone(&path);
            std::thread::spawn(move || {
                let body = vec![b'a' + n; 100_000];
                for _ in 0..30 {
                    manifold_core::persist::write_atomic(&path, &body).unwrap();
                }
            })
        })
        .collect();
    let reader = {
        let path = Arc::clone(&path);
        std::thread::spawn(move || {
            for _ in 0..300 {
                if let Ok(bytes) = std::fs::read(&*path) {
                    assert_eq!(bytes.len(), 100_000, "a reader saw a partial file");
                    assert!(bytes.iter().all(|b| *b == bytes[0]), "mixed contents");
                }
            }
        })
    };
    for w in writers {
        w.join().unwrap();
    }
    reader.join().unwrap();
}

// ---- scope errors

fn ask(engine: &Engine, text: &str, scope: Option<&str>) -> manifold_core::engine::QueryOutcome {
    engine.query(text, None, scope, &Cancel::new(), &mut |_| {})
}

#[test]
fn an_unknown_scope_is_an_error_naming_it_not_an_empty_answer() {
    let engine = Engine::new(registry(Arc::new(Usage::in_memory())));
    let outcome = ask(&engine, "x", Some("nowhere"));
    let error = outcome.error.expect("an error");
    assert!(error.contains("unknown scope 'nowhere'"), "{error}");
    assert!(ask(&engine, "x", Some("t")).error.is_none());
}

#[test]
fn a_prefix_whose_scope_item_is_missing_says_which_prefix_and_scope() {
    let engine = Engine::new(registry(Arc::new(Usage::in_memory())));
    let error = ask(&engine, "~hello", None).error.expect("an error");
    assert!(
        error.contains("prefix '~'") && error.contains("'gone-item'"),
        "{error}"
    );
}

#[test]
fn an_ambiguous_scope_is_an_error_naming_the_scope() {
    struct Twin;
    impl Provider for Twin {
        fn name(&self) -> &str {
            "twin"
        }
        fn query(&self, _: &Query, _: &Cancel, _: &mut Sink) {}
        fn resolve(&self, id: &str) -> Option<Item> {
            (id == "t").then(|| Item::new("t", "things", "thing", "t"))
        }
    }
    let engine = Engine::new(
        Registry::new()
            .provider(Arc::new(Things))
            .unwrap()
            .provider(Arc::new(Twin))
            .unwrap(),
    );
    let error = ask(&engine, "", Some("t")).error.expect("an error");
    assert!(
        error.contains("invalid scope 't'") && error.contains("things") && error.contains("twin"),
        "{error}"
    );
}

fn serve(registry: Registry, version: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: version.into(),
        build: "test".into(),
    };
    std::thread::spawn(move || server::serve(registry, info, listener));
    let socket = run_dir.join(server::SOCKET_NAME);
    (dir, socket)
}

#[test]
fn over_the_wire_a_bad_scope_fails_the_query_with_a_message_naming_it() {
    let (_dir, socket) = serve(registry(Arc::new(Usage::in_memory())), "test");
    let mut c = Client::connect(&socket).unwrap();
    c.hello("test", "test").unwrap();
    let e = c.query_with(None, Some("nowhere"), "").unwrap_err();
    assert!(e.to_string().contains("unknown scope 'nowhere'"), "{e}");
    // The connection is still good afterwards.
    assert_eq!(c.query("ok").unwrap().items.len(), 1);
}

// ---- deadlines

#[test]
fn a_daemon_that_never_answers_fails_with_a_clear_message() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_secs(30));
    });
    let mut c = Client::connect(&socket).unwrap();
    c.set_silence(Duration::from_millis(300)).unwrap();
    let start = Instant::now();
    let e = c.status().unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert!(e.to_string().contains("has not answered"), "{e}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_message_that_arrives_in_two_pieces_across_a_timeout_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .write_all(br#"{"type":"hello","version":"v","proto"#)
            .unwrap();
        std::thread::sleep(Duration::from_millis(600));
        stream.write_all(b"col\":\"p\",\"build\":\"b\"}\n").unwrap();
        std::thread::sleep(Duration::from_secs(5));
    });
    let mut c = Client::connect(&socket).unwrap();
    c.set_silence(Duration::from_millis(200)).unwrap();
    let mut timeouts = 0;
    let response = loop {
        match c.recv() {
            Ok(r) => break r,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => timeouts += 1,
            Err(e) => panic!("{e}"),
        }
    };
    assert!(timeouts >= 1, "the first read should have timed out");
    assert!(matches!(response, Response::Hello(h) if h.version == "v"));
}

#[test]
fn a_slow_query_outlasts_the_silence_limit_because_the_daemon_keeps_saying_it_is_alive() {
    let (_dir, socket) = serve(registry(Arc::new(Usage::in_memory())), "test");
    let mut c = Client::connect(&socket).unwrap();
    c.hello("test", "test").unwrap();
    // The query takes 2.5 s; the client tolerates 2.2 s of silence. Only the
    // daemon's heartbeat (every 2 s) makes this succeed.
    c.set_silence(Duration::from_millis(2200)).unwrap();
    let start = Instant::now();
    let result = c.query("slow").unwrap();
    assert!(start.elapsed() > Duration::from_millis(2300));
    assert_eq!(result.items.len(), 1);
}

// ---- version

#[test]
fn doctor_flags_a_build_whose_version_was_never_bumped() {
    let version_of = |version: &str| {
        let (_dir, socket) = serve(Registry::new(), version);
        let mut c = Client::connect(&socket).unwrap();
        c.hello(version, "test").unwrap();
        c.doctor()
            .unwrap()
            .into_iter()
            .find(|c| c.name == "version")
            .unwrap()
    };
    let bare = version_of("0.0.0");
    assert_eq!(bare.state, CheckState::Degraded);
    assert!(bare.detail.contains("0.0.0"), "{}", bare.detail);
    let dev = version_of("0.2.0-dev");
    assert_eq!(dev.state, CheckState::Ok);
    assert!(dev.detail.contains("development build"), "{}", dev.detail);
    let real = version_of("0.2.0");
    assert_eq!(real.state, CheckState::Ok);
    assert_eq!(real.detail, "0.2.0 (build test)");
}
