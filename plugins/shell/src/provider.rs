//! The provider: the prompt a prefix points at, the command you typed, and
//! the invocations (which no provider discovered: the actions that started
//! them did, and the store holds them).

use crate::capture::Lines;
use crate::store::{Run, Store, now};
use manifold_core::protocol::Check;
use manifold_core::{Cancel, Item, Matcher, Prefix, Provider, Query, Sink};
use manifold_domains::commands::{self as cmd, prop, state};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Scores that keep each kind of row where it belongs: what you typed first,
/// then running, then ended, each newest first (the run number is added).
const TYPED: u32 = 3_000_000_000;
const RUNNING: u32 = 2_000_000_000;
/// Remembered commands: between running and ended runs. The core adds how
/// much each is used, so the ones you run most come first; recency breaks ties.
const REMEMBERED: u32 = 1_500_000_000;
const ENDED: u32 = 1_000_000_000;

/// Output rows keep the order of the output: status first, then each line.
const STATUS_ROW: u32 = 2_000_000;
const NOTE_ROW: u32 = 1_999_000;
const LINE_ROW: u32 = 1_000_000;

/// How long, after a run ends, to wait for the last of its output to arrive
/// (something it started in the background may still hold the pipe open).
const OUTPUT_GRACE: Duration = Duration::from_millis(300);

pub struct Commands {
    store: Arc<Store>,
}

impl Commands {
    pub fn new(store: Arc<Store>) -> Self {
        Commands { store }
    }
}

pub fn invocation_item(run: &Run) -> Item {
    let mut item = Item::new(&run.id, cmd::DOMAIN, cmd::TYPE_INVOCATION, &run.line);
    item.detail = Some(match (run.state, run.exit_code) {
        (state::RUNNING, _) => format!("running for {} s", now().saturating_sub(run.started)),
        (s, Some(code)) if s != state::STOPPED => format!("{s} ({code})"),
        (s, _) => s.to_string(),
    });
    let props = &mut item.properties;
    props.insert(prop::COMMAND.into(), run.line.clone().into());
    props.insert(prop::STATE.into(), run.state.into());
    props.insert(prop::PID.into(), run.pid.into());
    props.insert(prop::STARTED.into(), run.started.into());
    if let Some(code) = run.exit_code {
        props.insert(prop::EXIT_CODE.into(), code.into());
    }
    if let Some(ended) = run.ended {
        props.insert(prop::ENDED.into(), ended.into());
    }
    item
}

/// "3 min ago", for how long ago something happened.
fn ago(secs: u64) -> String {
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

fn prompt_item() -> Item {
    let mut item = Item::new(
        cmd::PROMPT_ID,
        cmd::DOMAIN,
        cmd::TYPE_PROMPT,
        "Run a command",
    );
    item.detail = Some("type a command line".into());
    item
}

fn row(run: &Run, suffix: &str, label: String, detail: Option<String>) -> Item {
    let mut item = Item::new(
        format!("{}#{suffix}", run.id),
        cmd::DOMAIN,
        cmd::TYPE_OUTPUT_LINE,
        if label.is_empty() { " ".into() } else { label },
    );
    item.detail = detail;
    item
}

/// The status of a run in a few words: `exited (0) after 3 s`.
fn status_text(run: &Run) -> String {
    let took = run
        .ended
        .map(|e| format!(" after {} s", e.saturating_sub(run.started)))
        .unwrap_or_default();
    match (run.state, run.exit_code) {
        (state::RUNNING, _) => format!("running for {} s", now().saturating_sub(run.started)),
        (s, Some(code)) if s != state::STOPPED => format!("{s} ({code}){took}"),
        (s, _) => format!("{s}{took}"),
    }
}

impl Commands {
    /// The page for a run: its status, a note if output was dropped or hidden
    /// or never kept, then one row per line, in order.
    fn page(&self, run: &Run) -> Vec<(Item, u32)> {
        let mut rows = vec![(
            row(
                run,
                "status",
                status_text(run),
                Some(format!("$ {}", run.line)),
            ),
            STATUS_ROW,
        )];
        let Some(capture) = self.store.capture(&run.id) else {
            rows.push((
                row(
                    run,
                    "note",
                    "No output was kept: it was started with 'run' or 'terminal'. \
                     Use 'Run and show output' to see it."
                        .into(),
                    None,
                ),
                NOTE_ROW,
            ));
            return rows;
        };
        let Lines {
            lines,
            dropped_bytes,
            hidden_lines,
        } = capture.lines();
        if dropped_bytes > 0 || hidden_lines > 0 {
            let mut parts = Vec::new();
            if dropped_bytes > 0 {
                parts.push(format!(
                    "{dropped_bytes} bytes of older output were dropped (the last {} KiB are kept)",
                    crate::capture::KEEP_BYTES / 1024
                ));
            }
            if hidden_lines > 0 {
                parts.push(format!("{hidden_lines} earlier lines are not shown"));
            }
            rows.push((
                row(run, "note", format!("… {}", parts.join("; ")), None),
                NOTE_ROW,
            ));
        } else if lines.is_empty() && run.ended.is_some() {
            rows.push((row(run, "note", "(no output)".into(), None), NOTE_ROW));
        }
        for (n, line) in lines.into_iter().enumerate() {
            rows.push((row(run, &n.to_string(), line, None), LINE_ROW - n as u32));
        }
        rows
    }

    /// The output page for `scope`: waits for the run to end (so the page
    /// comes back whole), stopping early if the query is cancelled. A run
    /// whose output was not captured is shown at once.
    fn output_page(&self, scope: &str, text: &str, cancel: &Cancel, sink: &mut Sink) {
        let capture = self.store.capture(scope);
        let mut ended_at: Option<Instant> = None;
        let run = loop {
            if cancel.is_cancelled() {
                return;
            }
            let Some(run) = self.store.get(scope) else {
                return;
            };
            let settled = match &capture {
                None => true,
                Some(c) if run.ended.is_some() => {
                    c.is_complete()
                        || ended_at.get_or_insert_with(Instant::now).elapsed() > OUTPUT_GRACE
                }
                Some(_) => false,
            };
            if settled {
                break run;
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        let mut matcher = Matcher::new(text.trim());
        let rows: Vec<_> = self
            .page(&run)
            .into_iter()
            .filter(|(item, score)| *score == STATUS_ROW || matcher.score(&item.label).is_some())
            .collect();
        sink.emit_scored(rows);
    }
}

impl Provider for Commands {
    fn name(&self) -> &str {
        "commands"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == cmd::DOMAIN
    }

    /// Commands answer only to their prefix or to `list commands`: without
    /// one of those a query never turns into a command.
    fn query(&self, query: &Query, cancel: &Cancel, sink: &mut Sink) {
        if let Some(scope) = query
            .scope
            .as_deref()
            .filter(|s| self.store.get(s).is_some())
        {
            return self.output_page(scope, &query.text, cancel, sink);
        }
        let in_prompt = query.scope.as_deref() == Some(cmd::PROMPT_ID);
        let listing = query.scope.is_none() && query.domain.as_deref() == Some(cmd::DOMAIN);
        if !in_prompt && !listing {
            return;
        }
        let mut rows = Vec::new();
        if in_prompt
            && !query.text.trim().is_empty()
            && cmd::line_of_id(&cmd::command_id(&query.text)).is_some()
        {
            let mut typed = cmd::command_item(&query.text);
            typed.detail = Some("run".into());
            rows.push((typed, TYPED));
        }
        let mut matcher = Matcher::new(query.text.trim());
        let searching = !matcher.is_empty();
        for run in self.store.all() {
            // In the prompt, ended runs show up when you search for them; the
            // bare list is what is running and what you have run before.
            let ended = run.ended.is_some();
            if (in_prompt && ended && !searching) || matcher.score(&run.line).is_none() {
                continue;
            }
            let base = if ended { ENDED } else { RUNNING };
            rows.push((
                invocation_item(&run),
                base.saturating_add(run.n.min(900_000_000) as u32),
            ));
        }
        for (rank, entry) in self.store.history().list().into_iter().enumerate() {
            // What you typed is already the first row.
            if in_prompt && entry.line == query.text {
                continue;
            }
            let Some(score) = matcher.score(&entry.line) else {
                continue;
            };
            let recency = 10u32.saturating_sub(rank as u32);
            let mut item = cmd::command_item(&entry.line);
            item.detail = Some(format!("run {}", ago(now().saturating_sub(entry.last))));
            rows.push((item, REMEMBERED + score.min(1_000_000) + recency));
        }
        sink.emit_scored(rows);
    }

    fn resolve(&self, id: &str) -> Option<Item> {
        if id == cmd::PROMPT_ID {
            return Some(prompt_item());
        }
        if let Some(line) = cmd::line_of_id(id) {
            return Some(cmd::command_item(line));
        }
        if let Some((run_id, _)) = id.split_once('#') {
            let run = self.store.get(run_id)?;
            return self
                .page(&run)
                .into_iter()
                .map(|(i, _)| i)
                .find(|i| i.id == id);
        }
        self.store.get(id).map(|run| invocation_item(&run))
    }

    fn claimed_ids(&self) -> Vec<String> {
        vec![cmd::PROMPT_ID.into()]
    }

    /// An invocation sits under the prompt, so "back" returns to the list.
    fn parent(&self, id: &str) -> Option<String> {
        let run_id = id.split_once('#').map_or(id, |(run, _)| run);
        self.store.get(run_id).map(|_| cmd::PROMPT_ID.into())
    }

    fn prefixes(&self) -> Vec<Prefix> {
        vec![Prefix::new(
            cmd::PREFIX_NAME,
            cmd::PREFIX_DEFAULT,
            cmd::PROMPT_ID,
        )]
    }

    fn diagnose(&self) -> Vec<Check> {
        let (running, ended) = self.store.counts();
        vec![
            Check::ok(
                "commands",
                format!(
                    "{running} running, {ended} ended remembered (the last {} are kept in memory)",
                    crate::store::KEEP_ENDED
                ),
            ),
            self.store.history().diagnose(),
        ]
    }
}
