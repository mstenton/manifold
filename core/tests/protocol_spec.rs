//! docs/PROTOCOL.org is tested: every example parses with the real types and
//! writes back to the same JSON, every kind of message has one, the numbers it
//! states are the code's, and the daemon's own replies match the examples that
//! say they are what it sends.

use manifold_core::protocol::{MAX_REQUEST, MAX_RESPONSE, PROTOCOL, Request, Response};
use manifold_core::server::{self, ServerInfo};
use manifold_core::{Cancel, Provider, Query, Registry, Sink};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;

fn spec() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/PROTOCOL.org");
    std::fs::read_to_string(path).expect("docs/PROTOCOL.org")
}

/// The `#+name: ...` blocks of `#+begin_src json`, by name.
fn examples() -> BTreeMap<String, String> {
    let text = spec();
    let mut found = BTreeMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some(name) = line.strip_prefix("#+name: ") else {
            continue;
        };
        assert_eq!(lines.next(), Some("#+begin_src json"), "{name}");
        let body: Vec<&str> = lines.by_ref().take_while(|l| *l != "#+end_src").collect();
        assert!(
            found.insert(name.to_string(), body.join("\n")).is_none(),
            "{name} appears twice"
        );
    }
    found
}

/// Exhaustive on purpose: a new kind of message does not compile until it is
/// named here, and then the test below wants an example for it.
fn request_type(r: &Request) -> &'static str {
    match r {
        Request::Hello(_) => "hello",
        Request::Query { .. } => "query",
        Request::Act { .. } => "act",
        Request::Status { .. } => "status",
        Request::Doctor { .. } => "doctor",
        Request::Reload { .. } => "reload",
        Request::Shutdown { .. } => "shutdown",
        Request::Item { .. } => "item",
        Request::Relations { .. } => "relations",
        Request::Prefixes { .. } => "prefixes",
        Request::Scopes { .. } => "scopes",
        Request::Watch { .. } => "watch",
        Request::Unwatch { .. } => "unwatch",
    }
}

fn response_type(r: &Response) -> &'static str {
    match r {
        Response::Hello(_) => "hello",
        Response::Results { .. } => "results",
        Response::ActResult { .. } => "act_result",
        Response::Status { .. } => "status",
        Response::Doctor { .. } => "doctor",
        Response::Item { .. } => "item",
        Response::Relations { .. } => "relations",
        Response::Prefixes { .. } => "prefixes",
        Response::Scopes { .. } => "scopes",
        Response::Watching { .. } => "watching",
        Response::Update { .. } => "update",
        Response::Alive => "alive",
        Response::Error { .. } => "error",
    }
}

const REQUESTS: [&str; 13] = [
    "hello",
    "query",
    "act",
    "status",
    "doctor",
    "reload",
    "shutdown",
    "item",
    "relations",
    "prefixes",
    "scopes",
    "watch",
    "unwatch",
];
const RESPONSES: [&str; 13] = [
    "watching",
    "update",
    "alive",
    "hello",
    "results",
    "act_result",
    "status",
    "doctor",
    "item",
    "relations",
    "prefixes",
    "scopes",
    "error",
];

#[test]
fn every_example_is_what_the_real_types_read_and_write() {
    let all = examples();
    assert!(all.len() >= 25, "found only {} examples", all.len());
    let (mut requests, mut responses) = (Vec::new(), Vec::new());
    for (name, body) in &all {
        let as_json: Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{name}: {e}"));
        let written = if name.starts_with("request-") {
            let r: Request =
                serde_json::from_str(body).unwrap_or_else(|e| panic!("{name}: {e}\n{body}"));
            requests.push(request_type(&r));
            serde_json::to_value(&r).unwrap()
        } else if name.starts_with("response-") {
            let r: Response =
                serde_json::from_str(body).unwrap_or_else(|e| panic!("{name}: {e}\n{body}"));
            responses.push(response_type(&r));
            serde_json::to_value(&r).unwrap()
        } else {
            panic!("{name}: an example is named request-* or response-*");
        };
        assert_eq!(
            written, as_json,
            "{name}: not the canonical form (what the code writes differs)"
        );
    }
    for wanted in REQUESTS {
        assert!(
            requests.contains(&wanted),
            "no request example for {wanted}"
        );
    }
    for wanted in RESPONSES {
        assert!(
            responses.contains(&wanted),
            "no response example for {wanted}"
        );
    }
}

#[test]
fn the_numbers_and_names_the_page_states_are_the_codes() {
    let text = spec();
    for stated in [
        PROTOCOL.to_string(),
        MAX_REQUEST.to_string(),
        MAX_RESPONSE.to_string(),
    ] {
        assert!(text.contains(&stated), "the spec does not say {stated}");
    }
    let all = examples();
    for name in ["request-hello", "response-hello"] {
        let hello: Value = serde_json::from_str(&all[name]).unwrap();
        assert_eq!(hello["protocol"], PROTOCOL, "{name}");
    }
    // The three shapes the text calls out by name.
    let heartbeat: Response = serde_json::from_str(&all["response-heartbeat"]).unwrap();
    assert!(matches!(
        heartbeat,
        Response::Results {
            items: None,
            done: false,
            ..
        }
    ));
    let last: Response = serde_json::from_str(&all["response-final-without-items"]).unwrap();
    assert!(matches!(
        last,
        Response::Results {
            items: None,
            done: true,
            ..
        }
    ));
}

struct Nothing;

impl Provider for Nothing {
    fn name(&self) -> &str {
        "nothing"
    }
    fn query(&self, _: &Query, _: &Cancel, _: &mut Sink) {}
    fn resolve(&self, _: &str) -> Option<manifold_core::Item> {
        None
    }
}

fn serve() -> (tempfile::TempDir, UnixStream) {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("manifold");
    let listener = server::bind(&run_dir).unwrap();
    let info = ServerInfo {
        version: "test".into(),
        build: "test".into(),
    };
    let registry = Registry::new()
        .provider(std::sync::Arc::new(Nothing))
        .unwrap();
    std::thread::spawn(move || server::serve(registry, info, listener));
    let stream = UnixStream::connect(run_dir.join(server::SOCKET_NAME)).unwrap();
    (dir, stream)
}

fn reply(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

#[test]
fn the_daemons_own_replies_match_the_examples_that_say_they_are_its_replies() {
    let all = examples();
    let expected = |name: &str| -> Value { serde_json::from_str(&all[name]).unwrap() };
    let (_dir, stream) = serve();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);

    // Before hello: the documented refusal, word for word.
    writeln!(writer, "{}", all["request-status"]).unwrap();
    assert_eq!(reply(&mut reader), expected("response-error-no-hello"));

    // The documented hello is accepted, and answered with a hello of the same
    // protocol that names the daemon's pid.
    writeln!(writer, "{}", all["request-hello"]).unwrap();
    let hello = reply(&mut reader);
    let documented = expected("response-hello");
    assert_eq!(hello["type"], documented["type"]);
    assert_eq!(hello["protocol"], documented["protocol"]);
    assert!(hello["pid"].is_u64(), "{hello}");

    // A request it cannot read: the same kind of message, same lead-in.
    writeln!(writer, r#"{{"type":"frobnicate","id":1}}"#).unwrap();
    let bad = reply(&mut reader);
    let documented = expected("response-error-bad-request");
    assert_eq!(bad["type"], documented["type"]);
    assert!(
        bad["message"]
            .as_str()
            .unwrap()
            .starts_with("bad request: "),
        "{bad}"
    );
    assert!(
        documented["message"]
            .as_str()
            .unwrap()
            .starts_with("bad request: ")
    );

    // A query that is not newer than the last: the documented refusal shape.
    writeln!(writer, r#"{{"type":"query","gen":9,"text":"x"}}"#).unwrap();
    writeln!(writer, r#"{{"type":"query","gen":3,"text":"x"}}"#).unwrap();
    let mut refusal = None;
    for _ in 0..10 {
        let r = reply(&mut reader);
        if r["type"] == "error" {
            refusal = Some(r);
            break;
        }
    }
    let refusal = refusal.expect("an error for the old generation");
    assert_eq!(refusal, {
        let mut want = expected("response-error-generation");
        want["gen"] = 3.into();
        want["message"] = "generation must increase (latest is 9)".into();
        want
    });
}

#[test]
fn a_request_over_the_limit_is_answered_as_the_page_says_and_closed() {
    let all = examples();
    let (_dir, stream) = serve();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let sender = std::thread::spawn(move || {
        let _ = writer.write_all(&vec![b'a'; MAX_REQUEST + 10]);
        let _ = writer.write_all(b"\n");
    });
    assert_eq!(
        reply(&mut reader),
        serde_json::from_str::<Value>(&all["response-error-too-large"]).unwrap()
    );
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    assert!(rest.is_empty());
    sender.join().unwrap();
}

#[test]
fn the_daemons_watch_replies_match_the_examples_that_say_they_are_its_replies() {
    let all = examples();
    let expected = |name: &str| -> Value { serde_json::from_str(&all[name]).unwrap() };
    let (_dir, stream) = serve();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    writeln!(writer, "{}", all["request-hello"]).unwrap();
    reply(&mut reader);

    // The documented watch: accepted at the documented interval, then a baseline
    // that says what nothing knows (this daemon has no metrics).
    writeln!(writer, "{}", all["request-watch-items"]).unwrap();
    assert_eq!(reply(&mut reader), expected("response-watching"));
    let baseline = reply(&mut reader);
    assert_eq!(
        baseline,
        serde_json::json!({"type":"update","watch":1,"seq":1,
            "removed":["metric:cpu.use","metric:memory.used","metric:cpu.temperature"]})
    );

    // The same number twice: the documented refusal.
    writeln!(writer, "{}", all["request-watch-items"]).unwrap();
    assert_eq!(reply(&mut reader), expected("response-error-watch-number"));

    // A question that cannot be asked ends its watch with the documented error.
    writeln!(
        writer,
        r#"{{"type":"watch","id":11,"watch":2,"query":{{"text":"","scope":"nowhere","order":"stable"}}}}"#
    )
    .unwrap();
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(reply(&mut reader));
    }
    assert!(
        seen.contains(&expected("response-error-watch-ended")),
        "{seen:?}"
    );

    // Unwatch: an act_result.
    writeln!(writer, "{}", all["request-unwatch"]).unwrap();
    let ack = reply(&mut reader);
    assert_eq!(
        ack,
        serde_json::json!({"type":"act_result","id":12,"ok":true})
    );

    // A connection with a watch and nothing to say is told it is alive.
    writeln!(writer, "{}", all["request-watch-items"]).unwrap();
    reply(&mut reader); // watching
    reply(&mut reader); // baseline
    assert_eq!(reply(&mut reader), expected("response-alive"));
}
