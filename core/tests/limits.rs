//! What one client cannot do to the daemon or to the others: send a line
//! without end, or stop reading and hold a thread (and its work) forever.

use manifold_core::model::Item;
use manifold_core::protocol::MAX_REQUEST;
use manifold_core::server::{self, Options, ServerInfo};
use manifold_core::{Cancel, Client, Provider, Query, Registry, Sink};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn start(registry: Registry, options: Options) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    std::thread::spawn(move || {
        server::serve_options(registry, server::Reload::default(), info, listener, options)
    });
    let socket = run_dir.join(server::SOCKET_NAME);
    (dir, socket)
}

fn client(socket: &std::path::Path) -> Client {
    let mut c = Client::connect(socket).unwrap();
    c.hello("test", "test").unwrap();
    c
}

fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_request_line_over_the_limit_is_answered_by_name_and_the_connection_closed() {
    let (_dir, socket) = start(Registry::new(), Options::default());
    let stream = UnixStream::connect(&socket).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    // Twice the limit with no newline until the end. The daemon stops reading
    // at the limit, so this write may be cut off by its close: ignore that.
    let sender = std::thread::spawn(move || {
        let line = vec![b'a'; MAX_REQUEST * 2];
        let _ = writer.write_all(&line);
        let _ = writer.write_all(b"\n");
    });
    let mut reply = String::new();
    reader.read_line(&mut reply).unwrap();
    assert!(
        reply.contains("request too large (limit 1048576 bytes)"),
        "{reply}"
    );
    // Then the end of the connection (not a hang, not a second reply).
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    assert!(rest.is_empty(), "{} more bytes", rest.len());
    sender.join().unwrap();
    // Everyone else is unaffected.
    assert!(client(&socket).status().is_ok());
}

#[test]
fn a_request_exactly_at_the_limit_is_read() {
    let (_dir, socket) = start(Registry::new(), Options::default());
    let stream = UnixStream::connect(&socket).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    // A valid request padded with spaces to exactly the limit: `bad request`
    // would mean the line was cut; a reply at all means it was read whole.
    let head = br#"{"type":"status","id":1}"#;
    let mut line = head.to_vec();
    line.resize(MAX_REQUEST, b' ');
    line.push(b'\n');
    writer.write_all(&line).unwrap();
    let mut reply = String::new();
    reader.read_line(&mut reply).unwrap();
    assert!(reply.contains("send hello first"), "{reply}");
}

/// One result list far bigger than a socket buffer; then it waits to be
/// cancelled, and says so.
struct Big(Arc<AtomicBool>);

impl Provider for Big {
    fn name(&self) -> &str {
        "big"
    }

    fn query(&self, _: &Query, cancel: &Cancel, sink: &mut Sink) {
        let label = "x".repeat(2000);
        sink.emit(
            (0..4000)
                .map(|n| Item::new(format!("big:{n}"), "bd", "thing", label.clone()))
                .collect(),
        );
        let until = Instant::now() + Duration::from_secs(20);
        while !cancel.is_cancelled() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if cancel.is_cancelled() {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn resolve(&self, _: &str) -> Option<Item> {
        None
    }
}

#[test]
fn a_client_that_stops_reading_is_dropped_its_query_cancelled_and_others_are_served() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let (_dir, socket) = start(
        Registry::new()
            .provider(Arc::new(Big(Arc::clone(&cancelled))))
            .unwrap(),
        Options {
            write_deadline: Duration::from_millis(300),
        },
    );
    let mut observer = client(&socket);
    let baseline = observer.status().unwrap().clients;

    // Asks for 8 MB and never reads a byte of it.
    let mut stalled = client(&socket);
    stalled.start_query("x").unwrap();
    wait_for(
        "the stalled client to count",
        Duration::from_secs(5),
        || observer.status().unwrap().clients > baseline,
    );

    // Meanwhile another client is answered at once.
    let started = Instant::now();
    assert!(!observer.doctor().unwrap().is_empty());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );

    // Within the deadline (and a margin) the stalled client is gone and its
    // query was cancelled, not left running.
    wait_for(
        "the stalled client to be dropped",
        Duration::from_secs(5),
        || observer.status().unwrap().clients == baseline,
    );
    wait_for("its query to be cancelled", Duration::from_secs(5), || {
        cancelled.load(Ordering::SeqCst)
    });
    drop(stalled);
}
