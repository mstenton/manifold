//! The provider: the prompt a prefix points at, the command you typed, and
//! the invocations (which no provider discovered: the actions that started
//! them did, and the store holds them).

use crate::store::{Run, Store, now};
use manifold_core::protocol::Check;
use manifold_core::{Cancel, Item, Matcher, Prefix, Provider, Query, Sink};
use manifold_domains::commands::{self as cmd, prop, state};
use std::sync::Arc;

/// Scores that keep each kind of row where it belongs: what you typed first,
/// then running, then ended, each newest first (the run number is added).
const TYPED: u32 = 3_000_000_000;
const RUNNING: u32 = 2_000_000_000;
const ENDED: u32 = 1_000_000_000;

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

impl Provider for Commands {
    fn name(&self) -> &str {
        "commands"
    }

    fn serves(&self, domain: &str) -> bool {
        domain == cmd::DOMAIN
    }

    /// Commands answer only to their prefix or to `list commands`: without
    /// one of those a query never turns into a command.
    fn query(&self, query: &Query, _: &Cancel, sink: &mut Sink) {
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
        for run in self.store.all() {
            if matcher.score(&run.line).is_none() {
                continue;
            }
            let base = if run.ended.is_none() { RUNNING } else { ENDED };
            rows.push((
                invocation_item(&run),
                base.saturating_add(run.n.min(900_000_000) as u32),
            ));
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
        self.store.get(id).map(|run| invocation_item(&run))
    }

    fn claimed_ids(&self) -> Vec<String> {
        vec![cmd::PROMPT_ID.into()]
    }

    /// An invocation sits under the prompt, so "back" returns to the list.
    fn parent(&self, id: &str) -> Option<String> {
        self.store.get(id).map(|_| cmd::PROMPT_ID.into())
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
        vec![Check::ok(
            "commands",
            format!(
                "{running} running, {ended} ended remembered (the last {} are kept in memory)",
                crate::store::KEEP_ENDED
            ),
        )]
    }
}
