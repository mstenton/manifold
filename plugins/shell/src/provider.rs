//! The provider: the prompt a prefix points at, the command you typed, and
//! the invocations (which no provider discovered: the actions that started
//! them did, and the store holds them).

use crate::capture::Lines;
use crate::store::{Run, Store};
use manifold_core::protocol::Check;
use manifold_core::{Bell, Cancel, Candidate, Item, Live, Prefix, Provider, Query, Sink, Watching};
use manifold_domains::commands::{self as cmd, prop, state};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The layout of the `>` prompt, as groups (the core orders groups first in a
/// scope, then ranks inside each group): what you typed, what is running,
/// what you ran before, what has ended.
const TYPED: u32 = 0;
const RUNNING: u32 = 1;
const REMEMBERED: u32 = 2;
const ENDED: u32 = 3;

/// An output page is a layout, not a ranking: the status row, a note, then
/// each line at its own group, so the page stays in output order however the
/// query filters it (scoring decides which lines match, never their order).
const STATUS_GROUP: u32 = 0;
const NOTE_GROUP: u32 = 1;
const LINE_GROUP: u32 = 2;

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

/// A number that grows with time, finer than a second: the second, then a
/// tie-break (higher is newer) for things that happened within it.
fn moment(second: u64, within: u64) -> u64 {
    (second << 12) | (within & 0xfff)
}

pub fn invocation_item(run: &Run) -> Item {
    let mut item = Item::new(&run.id, cmd::DOMAIN, cmd::TYPE_INVOCATION, &run.line);
    // No clock in a running run's text: an item says the same thing until it
    // changes (a watcher would hold a stale number otherwise). How long it has
    // run is `started`; a frontend that wants "running for 12 s" works it out.
    item.subtitle = Some(match (run.state, run.exit_code) {
        (state::RUNNING, _) => "running".to_string(),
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
    if run.holds_output {
        props.insert(prop::HOLDS_OUTPUT.into(), true.into());
    }
    item
}

fn prompt_item() -> Item {
    let mut item = Item::new(
        cmd::PROMPT_ID,
        cmd::DOMAIN,
        cmd::TYPE_PROMPT,
        "Run a command",
    );
    item.subtitle = Some("type a command line".into());
    item
}

fn row(run: &Run, suffix: &str, label: String, detail: Option<String>) -> Item {
    let mut item = Item::new(
        format!("{}#{suffix}", run.id),
        cmd::DOMAIN,
        cmd::TYPE_OUTPUT_LINE,
        if label.is_empty() { " ".into() } else { label },
    );
    item.subtitle = detail;
    item
}

/// The status of a run in a few words: `exited (0) after 3 s`. A run that is
/// still going says only "running": how long is the row's `started`, which a
/// client turns into "running for 12 s" (an item holds no clock).
fn status_text(run: &Run) -> String {
    let took = run
        .ended
        .map(|e| format!(" after {} s", e.saturating_sub(run.started)))
        .unwrap_or_default();
    match (run.state, run.exit_code) {
        (state::RUNNING, _) => "running".to_string(),
        (s, Some(code)) if s != state::STOPPED => format!("{s} ({code}){took}"),
        (s, _) => format!("{s}{took}"),
    }
}

impl Commands {
    /// The page for a run: its status, a note if output was dropped or hidden
    /// or never kept, then one row per line, in order.
    /// The page for a run, in output order. The status and note rows are part
    /// of the page whatever is typed (pinned); the output lines match.
    fn page(&self, run: &Run) -> Vec<Candidate> {
        let pinned = |item: Item, group: u32| Candidate::new(item).pinned().group(group);
        let mut status = row(
            run,
            "status",
            status_text(run),
            Some(format!("$ {}", run.line)),
        );
        status
            .properties
            .insert(prop::STATE.into(), run.state.into());
        status
            .properties
            .insert(prop::STARTED.into(), run.started.into());
        if let Some(ended) = run.ended {
            status.properties.insert(prop::ENDED.into(), ended.into());
        }
        let mut rows = vec![pinned(status, STATUS_GROUP)];
        let Some(capture) = self.store.capture(&run.id) else {
            rows.push(pinned(
                row(
                    run,
                    "note",
                    "No output was kept: it was started with 'run' or 'terminal'. \
                     Use 'Run and show output' to see it."
                        .into(),
                    None,
                ),
                NOTE_GROUP,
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
            rows.push(pinned(
                row(run, "note", format!("… {}", parts.join("; ")), None),
                NOTE_GROUP,
            ));
        } else if lines.is_empty() && run.ended.is_some() {
            rows.push(pinned(
                row(run, "note", "(no output)".into(), None),
                NOTE_GROUP,
            ));
        }
        for (n, line) in lines.into_iter().enumerate() {
            rows.push(
                Candidate::new(row(run, &n.to_string(), line, None)).group(LINE_GROUP + n as u32),
            );
        }
        rows
    }

    /// The output page for `scope`: waits for the run to end (so the page
    /// comes back whole), stopping early if the query is cancelled. A run
    /// whose output was not captured is shown at once.
    fn output_page(&self, scope: &str, cancel: &Cancel, sink: &mut Sink) {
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
        sink.offer(self.page(&run));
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
            return self.output_page(scope, cancel, sink);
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
            typed.subtitle = Some("run".into());
            rows.push(Candidate::new(typed).name(query.text.trim()).group(TYPED));
        }
        let searching = !query.text.trim().is_empty();
        for run in self.store.all() {
            // In the prompt, ended runs show up when you search for them; the
            // bare list is what is running and what you have run before.
            let ended = run.ended.is_some();
            if in_prompt && ended && !searching {
                continue;
            }
            let group = if ended { ENDED } else { RUNNING };
            rows.push(
                Candidate::new(invocation_item(&run))
                    .name(run.line.clone())
                    .group(group)
                    .when(moment(run.started, run.n)),
            );
        }
        // Newest first: the position breaks ties inside one second.
        for (rank, entry) in self.store.history().list().into_iter().enumerate() {
            // What you typed is already the first row.
            if in_prompt && entry.line == query.text {
                continue;
            }
            let mut item = cmd::command_item(&entry.line);
            // When it ran is a number; the client says "3 min ago".
            item.properties.insert(prop::LAST.into(), entry.last.into());
            rows.push(
                Candidate::new(item)
                    .name(entry.line.clone())
                    .group(REMEMBERED)
                    .when(moment(entry.last, u64::MAX - rank as u64)),
            );
        }
        sink.offer(rows);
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
                .map(|c| c.item)
                .find(|i| i.id == id);
        }
        self.store.get(id).map(|run| invocation_item(&run))
    }

    fn claimed_ids(&self) -> Vec<String> {
        vec![cmd::PROMPT_ID.into()]
    }

    fn scopes(&self) -> Vec<Item> {
        vec![prompt_item()]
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

    /// What changes is the runs: one run (or a page of its output) and the
    /// lists that hold runs. A typed command, the prompt and a search that is
    /// not about commands never change by themselves.
    fn live(&self, what: Watching<'_>) -> Live {
        let runs = match what {
            Watching::Item(id) => {
                let run = id.split_once('#').map_or(id, |(run, _)| run);
                self.store.get(run).is_some()
            }
            Watching::Query(q) => {
                q.domain.as_deref() == Some(cmd::DOMAIN)
                    || q.scope.as_deref() == Some(cmd::PROMPT_ID)
                    || q.scope
                        .as_deref()
                        .is_some_and(|s| self.store.get(s).is_some())
            }
        };
        if runs { Live::Pushed } else { Live::Static }
    }

    fn attach(&self, bell: Bell) {
        self.store.set_bell(bell);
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
