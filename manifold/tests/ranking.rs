//! Ranking, tested against real queries.
//!
//! `tests/ranking/` holds a tree (made in a private home folder), a list of
//! apps, what has been used, past commands, and `queries`: each query and
//! what should be on top of the result, in order. The real daemon runs and the
//! real CLI searches, so this is the whole path a query takes.
//!
//! A case marked `pending:` fails today. The milestone that fixes it removes
//! the mark; a pending case that passes fails the suite, so marks cannot rot.
//! To add a case: add a line to `queries` (and whatever it needs to the other
//! files), run `cargo test -p manifold --test ranking`, and read the table.

mod common;

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const TREE: &str = include_str!("ranking/tree");
const APPS: &str = include_str!("ranking/apps");
const USAGE: &str = include_str!("ranking/usage");
const HISTORY: &str = include_str!("ranking/history");
const QUERIES: &str = include_str!("ranking/queries");
const PAGES: &str = include_str!("ranking/pages");

/// The lines of a fixture file that are not blank or comments.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
}

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [
            "run",
            "state/manifold",
            "config",
            "data/applications",
            "home",
        ] {
            std::fs::create_dir_all(w.p(d)).unwrap();
        }
        for line in lines(TREE) {
            let path = w.p("home").join(line.trim_end_matches('/'));
            if line.ends_with('/') {
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "").unwrap();
            }
        }
        for line in lines(APPS) {
            let (name, generic) = line
                .split_once('|')
                .map_or((line, None), |(n, g)| (n, Some(g)));
            let name = name.trim();
            let generic = generic
                .map(|g| format!("GenericName={}\n", g.trim()))
                .unwrap_or_default();
            // Exec=true: harmless, and these are only ever searched, never run.
            std::fs::write(
                w.p(&format!(
                    "data/applications/{}.desktop",
                    name.to_lowercase()
                )),
                format!("[Desktop Entry]\nType=Application\nName={name}\n{generic}Exec=true\n"),
            )
            .unwrap();
        }
        w.write_usage();
        w.write_history();
        w
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// The usage file (version 2): each line's count, used just now.
    fn write_usage(&self) {
        let home = self.p("home").display().to_string();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let entries: serde_json::Map<String, Value> = lines(USAGE)
            .map(|l| {
                let (id, n) = l.rsplit_once('|').expect("usage lines are `id | count`");
                (
                    id.trim().replace('~', &home),
                    serde_json::json!({"f": n.trim().parse::<f64>().unwrap(), "t": now}),
                )
            })
            .collect();
        std::fs::write(
            self.p("state/manifold/usage.json"),
            serde_json::json!({ "version": 2, "entries": entries }).to_string(),
        )
        .unwrap();
    }

    fn write_history(&self) {
        let total = lines(HISTORY).count() as u64;
        let commands: Vec<Value> = lines(HISTORY)
            .enumerate()
            .map(|(n, line)| serde_json::json!({"line": line, "last": 1_800_000_000 + total - n as u64}))
            .collect();
        std::fs::write(
            self.p("state/manifold/commands.json"),
            serde_json::json!({ "commands": commands }).to_string(),
        )
        .unwrap();
    }

    /// Search until the file walk has finished; the items, best first.
    fn search(&self, query: &str) -> Vec<Item> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let out = Command::new(env!("CARGO_BIN_EXE_manifold"))
                .args(["search", query, "--json", "--order", "ranked"])
                .env("XDG_RUNTIME_DIR", self.p("run"))
                .env("XDG_CONFIG_HOME", self.p("config"))
                .env("XDG_DATA_HOME", self.p("nothing-here"))
                .env("XDG_DATA_DIRS", self.p("data"))
                .env("XDG_STATE_HOME", self.p("state"))
                .env("HOME", self.p("home"))
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            if v["partial"] == false {
                return v["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| Item {
                        kind: i["type"].as_str().unwrap().into(),
                        label: i["label"].as_str().unwrap().into(),
                        // Rows of files carry no location text: clients build it.
                        detail: match i["subtitle"].as_str() {
                            Some(text) => text.to_string(),
                            None => {
                                let item: manifold_core::Item =
                                    serde_json::from_value(i.clone()).unwrap();
                                manifold_domains::files::location(&item, Some(&self.p("home")))
                                    .unwrap_or_default()
                            }
                        },
                    })
                    .collect();
            }
            assert!(Instant::now() < deadline, "the file walk never finished");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl World {
    fn command(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_manifold"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_DATA_HOME", self.p("nothing-here"))
            .env("XDG_DATA_DIRS", self.p("data"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("HOME", self.p("home"))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
    }

    /// Run `printf` over `output` ("a,b,c" prints three lines) and show its
    /// page; the labels of the rows that answer `typed` there, in order.
    fn page(&self, output: &str, typed: &str) -> Vec<String> {
        let lines: Vec<String> = output.split(',').map(|l| format!("'{l}'")).collect();
        let command = format!("command:printf '%s\\n' {}", lines.join(" "));
        let acted = self.command(&["act", &command, "show"]);
        let said = String::from_utf8_lossy(&acted.stdout).to_string();
        let run = said
            .trim()
            .strip_prefix("browse: ")
            .unwrap_or_else(|| panic!("no run to browse: {said} {:?}", acted.stderr))
            .to_string();
        let mut client =
            manifold_core::Client::connect(&self.p("run/manifold/manifold.sock")).unwrap();
        client.hello("test", "test").unwrap();
        let result = client
            .query_with(Some("commands"), Some(&run), typed)
            .unwrap();
        let mut labels: Vec<String> = result.items.into_iter().map(|i| i.label).collect();
        assert!(
            labels.len() > 1,
            "the status row and some lines: {labels:?}"
        );
        labels.remove(0); // the status row
        labels
    }
}

impl Drop for World {
    fn drop(&mut self) {
        common::reap(&self.p("run"));
    }
}

struct Item {
    kind: String,
    label: String,
    detail: String,
}

impl Item {
    fn show(&self) -> String {
        if self.detail.is_empty() {
            format!("{}:{}", self.kind, self.label)
        } else {
            format!("{}:{}@{}", self.kind, self.label, self.detail)
        }
    }
}

/// `[type:]label[@detail]`: does `item` fit?
fn fits(spec: &str, item: &Item) -> bool {
    // A label may hold ':' (a command line); the type is only the part before
    // the first ':' when it is one of ours.
    let (kind, rest) = match spec.split_once(':') {
        Some((k, r)) if ["app", "file", "folder", "command", "invocation"].contains(&k) => {
            (Some(k), r)
        }
        _ => (None, spec),
    };
    let (label, detail) = match rest.rsplit_once('@') {
        Some((l, d)) => (l, Some(d)),
        None => (rest, None),
    };
    kind.is_none_or(|k| k == item.kind)
        && label == item.label
        && detail.is_none_or(|d| d == item.detail)
}

struct Case {
    pending: bool,
    query: String,
    expected: Vec<String>,
}

fn cases() -> Vec<Case> {
    lines(QUERIES)
        .map(|line| {
            let (pending, line) = match line.strip_prefix("pending:") {
                Some(rest) => (true, rest.trim_start()),
                None => (false, line),
            };
            let (query, expected) = line.split_once("=>").expect("`query => spec | spec`");
            Case {
                pending,
                query: query.trim().to_string(),
                expected: expected
                    .split(" | ")
                    .map(|s| s.trim().to_string())
                    .collect(),
            }
        })
        .collect()
}

#[test]
fn every_query_has_the_result_it_should() {
    let w = World::new();
    let mut report = Vec::new();
    let mut problems = Vec::new();
    for case in cases() {
        let items = w.search(&case.query);
        let ok = case.expected.len() <= items.len()
            && case
                .expected
                .iter()
                .zip(&items)
                .all(|(spec, item)| fits(spec, item));
        let tag = match (ok, case.pending) {
            (true, false) => "ok",
            (false, true) => "pending (fails, as marked)",
            (true, true) => "PENDING CASE NOW PASSES: remove its `pending:`",
            (false, false) => "FAILS",
        };
        report.push(format!(
            "{tag:>28}  {:<10} wanted {}\n{:>28}  got    {}",
            case.query,
            case.expected.join(" | "),
            "",
            items
                .iter()
                .take(case.expected.len().max(4))
                .map(Item::show)
                .collect::<Vec<_>>()
                .join(" | ")
        ));
        if ok == case.pending {
            problems.push(case.query.clone());
        }
    }
    println!("{}", report.join("\n"));
    assert!(
        problems.is_empty(),
        "wrong: {problems:?}\n{}",
        report.join("\n")
    );
}

#[test]
fn the_fixture_files_agree_with_each_other() {
    // Every query's specs are well formed, and the file reading helpers work.
    for case in cases() {
        assert!(!case.expected.is_empty() && case.expected.iter().all(|s| !s.is_empty()));
    }
    assert!(lines(TREE).count() > 20 && lines(APPS).count() >= 5);
}

#[test]
fn an_output_page_keeps_the_order_of_the_output_while_the_query_filters_it() {
    let w = World::new();
    let mut wrong = Vec::new();
    for line in lines(PAGES) {
        let (left, expected) = line.split_once("=>").expect("`output ; typed => lines`");
        let (output, typed) = left.split_once(';').expect("`output ; typed`");
        let (output, typed) = (output.trim(), typed.trim());
        let expected: Vec<String> = expected
            .trim()
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();
        let got = w.page(output, typed);
        println!("page {output:?} typing {typed:?}: {got:?}");
        if got != expected {
            wrong.push(format!(
                "{output} ; {typed}: wanted {expected:?}, got {got:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn explain_says_the_class_and_the_parts_of_every_score() {
    let w = World::new();
    // The plain form: a line of why under each result.
    let plain = w.command(&["search", "hypr", "--order", "ranked", "--explain"]);
    let text = String::from_utf8_lossy(&plain.stdout).to_string();
    assert!(
        text.contains("class 1: the name is the query; score ")
            && text.contains("quality +99")
            && text.contains("depth +0")
            && text.contains("class 3: the name starts with the query"),
        "{text}"
    );
    // JSON: a `rank` on each item, in the order the daemon ranked them; the
    // parts only when asked.
    let json = w.command(&["search", "hypr", "--order", "ranked", "--json", "--explain"]);
    let v: Value = serde_json::from_slice(&json.stdout).unwrap();
    let items = v["items"].as_array().unwrap();
    assert!(v.get("ranks").is_none());
    let classes: Vec<u64> = items
        .iter()
        .map(|i| i["rank"]["class"].as_u64().unwrap())
        .collect();
    assert!(classes.windows(2).all(|c| c[0] <= c[1]), "{classes:?}");
    assert!(items[0]["rank"]["parts"].as_array().unwrap().len() >= 3);
    let quiet = w.command(&["search", "hypr", "--order", "ranked", "--json"]);
    let q: Value = serde_json::from_slice(&quiet.stdout).unwrap();
    assert!(q["items"][0]["rank"]["score"].is_i64());
    assert!(q["items"][0]["rank"].get("parts").is_none());
}
