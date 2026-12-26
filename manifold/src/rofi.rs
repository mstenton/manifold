//! `manifold rofi`: the rofi-blocks frontend.
//!
//! rofi starts this process (`-blocks-wrap 'manifold rofi'`). We read rofi's
//! events on stdin, one JSON object per line, and answer with whole pages on
//! stdout. The daemon is an ordinary client connection. Nothing here knows
//! what an app or a file is: it shows items, runs the default action on
//! Enter, and offers an item's own actions on Alt+Return.
//!
//! [`Frontend`] is the whole behaviour as a plain state machine: events and
//! daemon replies in, requests and pages out, no I/O. [`run`] only moves
//! lines between rofi, the machine and the daemon, so the behaviour is
//! testable without rofi.
//!
//! rofi-blocks' page and event shapes are a third party's contract; see
//! `docs/slices/01-apps-and-files.org` (milestone 5) for what was verified.

use crate::connect;
use manifold_core::protocol::{RelationInfo, Request, Response};
use manifold_core::{Context, Item, client};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::mpsc;

/// How rofi reports an event to us. `data` is the `data` of the row it is
/// about; we set that to a key naming what the row is (an item's *id*, an
/// action's number), so we never depend on label text or on where a row is
/// in a list that may have changed since the user looked at it.
const EVENT_FORMAT: &str =
    r#"{"name":"{{name_escaped}}","value":"{{value_escaped}}","data":"{{data_escaped}}"}"#;
const PROMPT: &str = "manifold";

/// What rofi told us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The text in the entry box changed.
    Input(String),
    /// Enter on a row, by its key (`None` if rofi didn't say which).
    Select(Option<String>),
    /// The highlighted row changed.
    Active(String),
    /// A custom key (`kb-custom-N`) was pressed, with the row it applies to.
    Key(u32, Option<String>),
}

/// Read one line of rofi's event JSON. Unknown events are ignored.
pub fn parse_event(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line).ok()?;
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let row = Some(text("data")).filter(|d| !d.is_empty());
    match text("name").as_str() {
        "input change" => Some(Event::Input(text("value"))),
        "select entry" => Some(Event::Select(row)),
        "active entry" => Some(Event::Active(row?)),
        "custom key" => Some(Event::Key(text("value").parse().ok()?, row)),
        _ => None,
    }
}

/// What the machine wants done.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    Send(Request),
    Page(Value),
    Exit,
}

/// What a row does when chosen.
#[derive(Debug, Clone, PartialEq)]
enum Row {
    /// An item (by position in the current list): Enter runs its default action.
    Item(usize),
    /// ".." in a folder: look in this item (or go back to search).
    Up(Option<String>),
    /// One of the open item's actions (by index into its list).
    Action(usize),
    /// One of the open item's relations (by index into its list): follow it.
    Relation(usize),
    /// The first row of the actions page.
    Back,
}

#[derive(Debug, Clone, PartialEq)]
enum View {
    /// Everything, or what matches the text.
    Search,
    /// Inside a folder (the item id to look in).
    Inside(String),
    /// The actions of one item, over the view it came from. `relations` is
    /// what the daemon said its relations are (asked when the page opens, so
    /// it fills in a moment later); `asked` is the request waiting for it.
    Actions {
        item: Box<Item>,
        from: Box<View>,
        relations: Vec<RelationInfo>,
        asked: Option<u64>,
        /// The request for the whole item (a row holds its default action
        /// only), while it waits.
        asked_item: Option<u64>,
    },
    /// What a relation of an item leads to: a list of items, as a search is,
    /// narrowed by what is typed.
    Related {
        item: Box<Item>,
        relation: RelationInfo,
        /// For an action on a pair: its id. Choosing an item then acts on
        /// `item` with this action and the choice as the second item.
        action: Option<String>,
        from: Box<View>,
    },
}

pub struct Frontend {
    view: View,
    text: String,
    generation: u64,
    next_request: u64,
    /// Results of the current query so far.
    items: Vec<Item>,
    /// Nothing has arrived for the current query yet, so the old page stays.
    waiting: bool,
    /// The current query has finished (so `parent` is known).
    finished: bool,
    partial: bool,
    parent: Option<String>,
    /// The rows of the page last sent, each under the key rofi echoes back.
    rows: Vec<(String, Row)>,
    /// The key of the highlighted row.
    active: Option<String>,
    message: Option<String>,
    /// What the last finished query was scoped to (a prefix or a folder), as
    /// the daemon named it: the prompt says it, so you can tell where you are.
    scope_label: Option<String>,
    /// What was in rofi's entry box when we last emptied it for a new page.
    /// rofi-blocks reloads its view after a selection and may put the old
    /// text back *after* our empty `input`, then reports it as typed. The
    /// first report of exactly this text is that echo, not the user: we send
    /// the empty input again instead of searching for it.
    stale_input: Option<String>,
    /// The item and action an `act` in flight is for.
    acting: Option<(u64, Box<Item>)>,
    /// Seconds since the epoch, asked when a row is drawn (a test sets it).
    clock: fn() -> u64,
    /// The page sent last, so a closing message that changes nothing does not
    /// redraw it.
    last_page: Option<Value>,
}

impl Default for Frontend {
    fn default() -> Self {
        Self::new()
    }
}

impl Frontend {
    pub fn new() -> Self {
        Frontend {
            view: View::Search,
            text: String::new(),
            generation: 0,
            next_request: 1,
            items: Vec::new(),
            waiting: false,
            finished: false,
            partial: false,
            parent: None,
            rows: Vec::new(),
            active: None,
            message: None,
            scope_label: None,
            stale_input: None,
            acting: None,
            last_page: None,
            clock: unix_now,
        }
    }

    /// What to do before rofi has said anything: show everything.
    pub fn start(&mut self) -> Vec<Out> {
        let mut out = vec![Out::Page(self.page(None))];
        out.push(self.query());
        out
    }

    fn query(&mut self) -> Out {
        self.generation += 1;
        self.waiting = true;
        self.finished = false;
        let (scope, relation) = match &self.view {
            View::Inside(scope) => (Some(scope.clone()), None),
            View::Related { item, relation, .. } => {
                (Some(item.id.clone()), Some(relation.name.clone()))
            }
            _ => (None, None),
        };
        Out::Send(Request::Query {
            generation: self.generation,
            text: self.text.clone(),
            domain: None,
            scope,
            relation,
            explain: false,
            // A launcher wants the ranked list; a bare query gets the stable one.
            order: manifold_core::Order::Ranked,
            // rofi types a prefix on purpose: the daemon expands it.
            literal: false,
        })
    }

    pub fn event(&mut self, event: Event) -> Vec<Out> {
        match event {
            Event::Input(text) => {
                match self.stale_input.as_deref() {
                    Some(stale) if stale == text => {
                        self.stale_input = None;
                        return vec![Out::Page(self.page(Some("")))];
                    }
                    // rofi reporting the empty box we asked for.
                    Some(_) if text.is_empty() => {}
                    _ => self.stale_input = None,
                }
                if text == self.text || matches!(self.view, View::Actions { .. }) {
                    return Vec::new();
                }
                self.text = text;
                self.message = None;
                vec![self.query()]
            }
            Event::Active(row) => {
                self.active = Some(row);
                Vec::new()
            }
            Event::Select(row) => match self.row(row) {
                Some(Row::Item(i)) => {
                    let picked = self.items[i].clone();
                    match &self.view {
                        // Choosing the second item of an action on a pair.
                        View::Related {
                            item,
                            action: Some(action),
                            ..
                        } => {
                            let (first, action) = ((**item).clone(), action.clone());
                            self.act_with(first, Some(action), Some(picked.id))
                        }
                        _ => self.act(picked, None),
                    }
                }
                Some(Row::Relation(n)) => match &self.view {
                    View::Actions {
                        item, relations, ..
                    } => {
                        let (item, relation) = ((**item).clone(), relations[n].clone());
                        let from = Box::new(self.view.clone());
                        self.view = View::Related {
                            item: Box::new(item),
                            relation,
                            action: None,
                            from,
                        };
                        self.reset_text()
                    }
                    _ => Vec::new(),
                },
                Some(Row::Action(a)) => match &self.view {
                    View::Actions { item, .. } => {
                        let chosen = item.actions[a].clone();
                        let first = (**item).clone();
                        match chosen.with {
                            // On a pair: choose the second item first.
                            Some(relation) => {
                                let from = Box::new(self.view.clone());
                                self.view = View::Related {
                                    item: Box::new(first),
                                    relation: RelationInfo {
                                        name: relation,
                                        label: chosen.label.clone(),
                                        kind: "queried".into(),
                                    },
                                    action: Some(chosen.id),
                                    from,
                                };
                                self.reset_text()
                            }
                            None => self.act(first, Some(chosen.id)),
                        }
                    }
                    _ => Vec::new(),
                },
                Some(Row::Up(to)) => {
                    self.view = to.map_or(View::Search, View::Inside);
                    self.reset_text()
                }
                Some(Row::Back) => {
                    if let View::Actions { from, .. } | View::Related { from, .. } = &self.view {
                        self.view = (**from).clone();
                    }
                    self.reset_text()
                }
                None => Vec::new(),
            },
            Event::Key(1, row) => match self.row(row) {
                Some(Row::Item(i)) => {
                    let item = self.items[i].clone();
                    if item.actions.is_empty() && item.more_actions == 0 {
                        self.message = Some(format!("{} has no actions", item.label));
                        return vec![Out::Page(self.page(None))];
                    }
                    let from = Box::new(self.view.clone());
                    // The page opens at once; the relations follow in a moment.
                    let asked = self.next_request;
                    let asked_item = asked + 1;
                    self.next_request += 2;
                    let requests = [
                        Request::Relations {
                            id: asked,
                            item: item.id.clone(),
                        },
                        Request::Item {
                            detail: false,
                            id: asked_item,
                            item: item.id.clone(),
                        },
                    ];
                    self.view = View::Actions {
                        item: Box::new(item),
                        from,
                        relations: Vec::new(),
                        asked: Some(asked),
                        asked_item: Some(asked_item),
                    };
                    self.message = None;
                    // A new page: its entry box starts empty too.
                    self.forget_text();
                    let mut outs = vec![Out::Page(self.page(Some("")))];
                    outs.extend(requests.into_iter().map(Out::Send));
                    outs
                }
                _ => Vec::new(),
            },
            Event::Key(..) => Vec::new(),
        }
    }

    /// The row an event is about: the one rofi named, else the highlighted one.
    /// A key that is not on the page any more (the list changed under the
    /// user's finger) names nothing, and nothing happens.
    fn row(&self, named: Option<String>) -> Option<Row> {
        let key = named.or_else(|| self.active.clone())?;
        self.rows
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, row)| row.clone())
    }

    /// The entry box is being emptied for a new page: remember what it held
    /// (see `stale_input`).
    fn forget_text(&mut self) {
        let old = std::mem::take(&mut self.text);
        // An already empty box (a second new page in a row) keeps what the
        // first one remembered.
        if !old.is_empty() {
            self.stale_input = Some(old);
        }
    }

    /// Start over in the current view with an empty entry box.
    fn reset_text(&mut self) -> Vec<Out> {
        self.forget_text();
        self.message = None;
        self.parent = None;
        self.scope_label = None;
        self.items.clear();
        let q = self.query();
        vec![Out::Page(self.page(Some(""))), q]
    }

    fn act(&mut self, item: Item, action: Option<String>) -> Vec<Out> {
        self.act_with(item, action, None)
    }

    fn act_with(&mut self, item: Item, action: Option<String>, with: Option<String>) -> Vec<Out> {
        let id = self.next_request;
        self.next_request += 1;
        let request = Request::Act {
            id,
            item: item.id.clone(),
            action,
            with,
            // A launcher has no working directory worth passing on: rofi's is
            // wherever the compositor started it. Its environment is the
            // session's, which is what launched programs should get.
            context: Some(match std::env::var("HOME") {
                Ok(home) if !home.is_empty() => Context::from_process_in(home),
                _ => Context::from_process(),
            }),
        };
        self.acting = Some((id, Box::new(item)));
        vec![Out::Send(request)]
    }

    /// Whether a request is waiting for the daemon (a query that has not
    /// finished, or an action). Only then does silence from the daemon mean
    /// something.
    pub fn in_flight(&self) -> bool {
        !self.finished || self.acting.is_some()
    }

    /// The daemon said nothing for too long while a request was in flight:
    /// give up on it and say so on the page, instead of waiting forever.
    pub fn stalled(&mut self, message: String) -> Vec<Out> {
        self.finished = true;
        self.waiting = false;
        self.acting = None;
        self.message = Some(message);
        vec![Out::Page(self.page(None))]
    }

    pub fn daemon(&mut self, response: Response) -> Vec<Out> {
        match response {
            Response::Results {
                generation,
                items,
                partial,
                done,
                parent,
                scope,
                ..
            } if generation == self.generation => {
                if self.waiting && (items.is_some() || done) {
                    self.items.clear();
                    self.waiting = false;
                }
                // A snapshot is the whole list in its order: shown as sent.
                if let Some(list) = items {
                    self.items = list;
                }
                if done {
                    self.finished = true;
                    self.partial = partial;
                    self.parent = parent;
                    self.scope_label = scope.map(|s| s.label);
                }
                if matches!(self.view, View::Actions { .. }) {
                    return Vec::new();
                }
                // The closing message often changes nothing (the list came
                // in the last snapshot): then there is nothing to redraw.
                let before = self.last_page.take();
                let page = self.page(None);
                if before.as_ref() == Some(&page) {
                    return Vec::new();
                }
                vec![Out::Page(page)]
            }
            Response::Relations { id, relations } => match &mut self.view {
                View::Actions {
                    relations: shown,
                    asked,
                    ..
                } if *asked == Some(id) => {
                    *asked = None;
                    *shown = relations.unwrap_or_default();
                    vec![Out::Page(self.page(None))]
                }
                _ => Vec::new(),
            },
            Response::Item { id, item } => match &mut self.view {
                View::Actions {
                    item: shown,
                    asked_item,
                    ..
                } if *asked_item == Some(id) => {
                    *asked_item = None;
                    if let Some(full) = item {
                        **shown = full;
                    }
                    vec![Out::Page(self.page(None))]
                }
                _ => Vec::new(),
            },
            Response::ActResult {
                id,
                ok,
                error,
                browse,
            } if self.acting.as_ref().is_some_and(|(a, _)| *a == id) => {
                self.acting = None;
                match (ok, browse) {
                    (true, Some(path)) => {
                        self.view = View::Inside(path);
                        self.reset_text()
                    }
                    (true, None) => vec![Out::Exit],
                    (false, _) => {
                        self.message = Some(error.unwrap_or_else(|| "failed".into()));
                        vec![Out::Page(self.page(None))]
                    }
                }
            }
            Response::Error {
                message,
                generation,
                ..
            } => {
                // An error for the current query ends it (a bad scope, say).
                if generation == Some(self.generation) {
                    self.finished = true;
                    self.waiting = false;
                }
                self.message = Some(message);
                vec![Out::Page(self.page(None))]
            }
            _ => Vec::new(),
        }
    }

    /// Build the page for the current view, and remember what each row is.
    /// `input`, when given, replaces what is typed in rofi's entry box.
    fn page(&mut self, input: Option<&str>) -> Value {
        let mut lines = Vec::new();
        self.rows.clear();
        let mut note = self.message.clone();
        let prompt = match &self.view {
            View::Search => self
                .scope_label
                .clone()
                .unwrap_or_else(|| PROMPT.to_string()),
            // A folder reads best as its full path; anything else (a run's
            // output, say) by the name the daemon gave it, not its id.
            View::Inside(scope) if scope.starts_with('/') => scope.clone(),
            View::Inside(scope) => self.scope_label.clone().unwrap_or_else(|| scope.clone()),
            View::Actions { item, .. } => item.label.clone(),
            View::Related { item, relation, .. } => {
                format!("{} → {}", item.label, relation.label)
            }
        };
        match &self.view {
            View::Actions {
                item, relations, ..
            } => {
                lines.push(line("← back", None, "back"));
                self.rows.push(("back".into(), Row::Back));
                for (n, action) in item.actions.iter().enumerate() {
                    let key = format!("action:{n}");
                    lines.push(line(&action.label, None, &key));
                    self.rows.push((key, Row::Action(n)));
                }
                for (n, relation) in relations.iter().enumerate() {
                    // An action that takes its second item from a relation is
                    // already a row of its own (and choosing it follows it).
                    if item
                        .actions
                        .iter()
                        .any(|a| a.with.as_deref() == Some(&relation.name))
                    {
                        continue;
                    }
                    let key = format!("relation:{n}");
                    lines.push(line(&format!("→ {}", relation.label), None, &key));
                    self.rows.push((key, Row::Relation(n)));
                }
            }
            view => {
                for (n, item) in self.items.iter().enumerate() {
                    let key = format!("item:{}", item.id);
                    // Only a merged search mixes kinds, so only it names them;
                    // inside a folder or an output page they would be noise.
                    let detail = shown_detail(item, (self.clock)());
                    let tag = match view {
                        View::Search => tagged(item, detail.as_deref()),
                        _ => detail.unwrap_or_default(),
                    };
                    lines.push(line(&shown_label(item, (self.clock)()), Some(&tag), &key));
                    self.rows.push((key, Row::Item(n)));
                }
                if matches!(view, View::Related { .. }) {
                    lines.push(line("← back", None, "back"));
                    self.rows.push(("back".into(), Row::Back));
                }
                // The way up is only known when the query has finished.
                if matches!(view, View::Inside(_)) && self.finished {
                    let up = self.parent.clone();
                    let label = if up.is_some() { ".." } else { "← search" };
                    lines.push(line(label, None, "up"));
                    self.rows.push(("up".into(), Row::Up(up)));
                }
                if note.is_none() && self.partial {
                    note = Some("more results may still be coming".into());
                }
            }
        }
        let mut page = json!({
            "prompt": prompt,
            "input action": "send",
            "event format": EVENT_FORMAT,
            "lines": lines,
        });
        if let Some(note) = note {
            page["message"] = Value::String(escape(&note));
        }
        if let Some(input) = input {
            page["input"] = Value::String(input.into());
        }
        self.last_page = Some(page.clone());
        page
    }
}

/// What follows an item's label: its type, dim, then its detail ("folder ·
/// ~/Projects"). The list is one merged ranking, so the type is how you tell
/// an app from a folder of the same name.
fn tagged(item: &Item, detail: Option<&str>) -> String {
    match detail.filter(|d| !d.is_empty()) {
        Some(detail) => format!("{} · {detail}", item.kind),
        None => item.kind.clone(),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long a run that is still going has been running, from its `started`
/// property: the daemon's items hold no clock, so this frontend works the
/// number out (an invocation says "running", and so does a page's status row).
fn running_for(item: &Item, now: u64) -> Option<String> {
    use manifold_domains::commands::{DOMAIN, TYPE_INVOCATION, TYPE_OUTPUT_LINE, prop, state};
    let a_run =
        item.domain == DOMAIN && [TYPE_INVOCATION, TYPE_OUTPUT_LINE].contains(&item.kind.as_str());
    let running = item.properties.get(prop::STATE).and_then(|v| v.as_str()) == Some(state::RUNNING);
    let started = item
        .properties
        .get(prop::STARTED)
        .and_then(|v| v.as_u64())?;
    (a_run && running).then(|| format!("running for {} s", now.saturating_sub(started)))
}

/// The text after an item's label as this frontend draws it. A run that is
/// still going is "running for 12 s" (see [`running_for`]) and a remembered
/// command says when it last ran ("run 3 min ago") from its `last` property.
/// Anything else shows the item's own detail.
fn shown_detail(item: &Item, now: u64) -> Option<String> {
    use manifold_domains::commands::{DOMAIN, TYPE_COMMAND, TYPE_INVOCATION, ago, prop};
    if item.kind == TYPE_INVOCATION
        && let Some(text) = running_for(item, now)
    {
        return Some(text);
    }
    if item.domain == DOMAIN
        && item.kind == TYPE_COMMAND
        && let Some(last) = item.properties.get(prop::LAST).and_then(|v| v.as_u64())
    {
        return Some(format!("run {}", ago(now.saturating_sub(last))));
    }
    // Rows of files do not carry where they are; it is built from the path.
    item.subtitle.clone().or_else(|| {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        manifold_domains::files::location(item, home.as_deref())
    })
}

/// An item's label as this frontend draws it: a page's status row reads
/// "running for 12 s" while the run goes, from the clock here and the row's
/// `started`. Any other label is the item's own.
fn shown_label(item: &Item, now: u64) -> String {
    use manifold_domains::commands::TYPE_OUTPUT_LINE;
    if item.kind == TYPE_OUTPUT_LINE
        && let Some(text) = running_for(item, now)
    {
        return text;
    }
    item.label.clone()
}

/// One row. `key` is what events echo back to us (see [`Event`]).
fn line(label: &str, detail: Option<&str>, key: &str) -> Value {
    let mut text = escape(label);
    if let Some(detail) = detail.filter(|d| !d.is_empty()) {
        text.push_str(&format!(
            "  <span alpha=\"55%\" size=\"small\">{}</span>",
            escape(detail)
        ));
    }
    json!({"text": text, "markup": true, "data": key})
}

/// Escape text for Pango markup, which rofi uses for rows and messages.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() && c != '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

enum Message {
    Rofi(Event),
    RofiClosed,
    Daemon(Response),
    DaemonLost(String),
}

/// Run until rofi closes, the action is done, or the daemon goes away.
pub fn run() -> Result<(), String> {
    let (mut reader, mut writer) = connect::connect()?.split();
    let (tx, rx) = mpsc::channel();

    let events = tx.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(event) = parse_event(&line) {
                let _ = events.send(Message::Rofi(event));
            }
        }
        let _ = events.send(Message::RofiClosed);
    });
    std::thread::spawn(move || {
        loop {
            match reader.recv() {
                Ok(response) => {
                    let _ = tx.send(Message::Daemon(response));
                }
                Err(e) => {
                    let _ = tx.send(Message::DaemonLost(e.to_string()));
                    break;
                }
            }
        }
    });

    let mut frontend = Frontend::new();
    let mut outs = frontend.start();
    let mut stdout = std::io::stdout();
    // The last time we sent the daemon something or heard from it: silence is
    // measured from there, and only while a request is in flight.
    let mut last_contact = std::time::Instant::now();
    loop {
        for out in outs {
            match out {
                Out::Page(page) => {
                    writeln!(stdout, "{page}")
                        .and_then(|()| stdout.flush())
                        .map_err(|e| format!("cannot write to rofi: {e}"))?;
                }
                Out::Send(request) => {
                    last_contact = std::time::Instant::now();
                    writer
                        .send(&request)
                        .map_err(|e| format!("lost the daemon: {e}"))?
                }
                Out::Exit => return Ok(()),
            }
        }
        outs = match rx.recv_timeout(std::time::Duration::from_secs(1)) {
            Ok(Message::Rofi(event)) => frontend.event(event),
            Ok(Message::Daemon(response)) => {
                last_contact = std::time::Instant::now();
                frontend.daemon(response)
            }
            Ok(Message::RofiClosed) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Message::DaemonLost(e)) => return Err(format!("lost the daemon: {e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if frontend.in_flight() && last_contact.elapsed() > client::SILENCE {
                    last_contact = std::time::Instant::now();
                    frontend.stalled(format!(
                        "The daemon has not answered for {} s. Try again, or run `manifold doctor`.",
                        client::SILENCE.as_secs()
                    ))
                } else {
                    Vec::new()
                }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifold_core::Action;

    fn item(id: &str, label: &str) -> Item {
        let mut item = Item::new(id, "apps", "app", label);
        item.actions = vec![
            Action::new("launch", "Launch").as_default(),
            Action::new("action:new", "New window"),
        ];
        item
    }

    /// The closing message of a query whose list did not change.
    fn end(generation: u64, parent: Option<&str>) -> Response {
        Response::Results {
            generation,
            items: None,
            ranks: Vec::new(),
            partial: false,
            done: true,
            parent: parent.map(Into::into),
            scope: None,
        }
    }

    fn results(generation: u64, items: Vec<Item>, done: bool, parent: Option<&str>) -> Response {
        Response::Results {
            generation,
            items: Some(items),
            ranks: Vec::new(),
            partial: false,
            done,
            parent: parent.map(Into::into),
            scope: None,
        }
    }

    /// The key rofi would echo for the row at `n` on the page last sent.
    fn key(f: &Frontend, n: usize) -> String {
        f.rows[n].0.clone()
    }

    fn page(outs: &[Out]) -> &Value {
        outs.iter()
            .rev()
            .find_map(|o| match o {
                Out::Page(p) => Some(p),
                _ => None,
            })
            .expect("a page")
    }

    fn query(outs: &[Out]) -> (u64, String, Option<String>) {
        outs.iter()
            .find_map(|o| match o {
                Out::Send(Request::Query {
                    generation,
                    text,
                    scope,
                    ..
                }) => Some((*generation, text.clone(), scope.clone())),
                _ => None,
            })
            .expect("a query")
    }

    fn act(outs: &[Out]) -> (u64, String, Option<String>) {
        outs.iter()
            .find_map(|o| match o {
                Out::Send(Request::Act {
                    id, item, action, ..
                }) => Some((*id, item.clone(), action.clone())),
                _ => None,
            })
            .expect("an act")
    }

    fn texts(page: &Value) -> Vec<String> {
        page["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["text"].as_str().unwrap().to_string())
            .map(|t| match t.split_once("  <span") {
                // The dim tag after the label (type and detail) is checked
                // by its own tests; most tests care about the labels.
                Some((label, _)) => label.to_string(),
                None => t,
            })
            .collect()
    }

    fn tag(page: &Value, row: usize) -> String {
        let t = page["lines"][row]["text"].as_str().unwrap();
        t.split_once("size=\"small\">")
            .map(|(_, rest)| rest.trim_end_matches("</span>").to_string())
            .unwrap_or_default()
    }

    /// A frontend that has shown two apps.
    fn shown() -> Frontend {
        let mut f = Frontend::new();
        f.start();
        f.daemon(results(
            1,
            vec![item("a.desktop", "Alpha"), item("b.desktop", "Beta")],
            true,
            None,
        ));
        f
    }

    #[test]
    fn rofi_events_are_read_from_its_json() {
        let line = |name: &str, value: &str, data: &str| {
            json!({"name": name, "value": value, "data": data}).to_string()
        };
        assert_eq!(
            parse_event(&line("input change", "hy\"pr", "")),
            Some(Event::Input("hy\"pr".into()))
        );
        assert_eq!(
            parse_event(&line("select entry", "x", "item:a.desktop")),
            Some(Event::Select(Some("item:a.desktop".into())))
        );
        assert_eq!(
            parse_event(&line("select entry", "x", "")),
            Some(Event::Select(None))
        );
        assert_eq!(
            parse_event(&line("active entry", "x", "up")),
            Some(Event::Active("up".into()))
        );
        assert_eq!(
            parse_event(&line("custom key", "1", "action:4")),
            Some(Event::Key(1, Some("action:4".into())))
        );
        assert_eq!(parse_event(&line("delete entry", "", "")), None);
        assert_eq!(parse_event("not json"), None);
    }

    #[test]
    fn it_starts_by_asking_for_everything_and_telling_rofi_how_to_report() {
        let outs = Frontend::new().start();
        let first = page(&outs);
        assert_eq!(first["input action"], "send");
        assert_eq!(first["event format"], EVENT_FORMAT);
        assert_eq!(query(&outs), (1, String::new(), None));
    }

    #[test]
    fn rofi_asks_for_the_ranked_order_every_time() {
        let mut f = Frontend::new();
        let first = f.start();
        let mut typed = f.event(Event::Input("hy".into()));
        typed.extend(first);
        let orders: Vec<_> = typed
            .iter()
            .filter_map(|o| match o {
                Out::Send(Request::Query { order, .. }) => Some(*order),
                _ => None,
            })
            .collect();
        assert_eq!(orders.len(), 2, "the start query and the typed one");
        assert!(orders.iter().all(|o| *o == manifold_core::Order::Ranked));
    }

    #[test]
    fn rows_show_label_type_and_detail_escaped_with_the_item_id_as_data() {
        let mut f = Frontend::new();
        f.start();
        let mut tricky = item("t", "R&D <b> \"x\"");
        tricky.subtitle = Some("~/a&b".into());
        let outs = f.daemon(results(1, vec![tricky, item("b", "Beta")], true, None));
        let p = page(&outs);
        assert_eq!(texts(p)[0], "R&amp;D &lt;b&gt; &quot;x&quot;");
        assert_eq!(tag(p, 0), "app · ~/a&amp;b", "the type, then the detail");
        assert_eq!(tag(p, 1), "app", "no detail: just the type");
        assert_eq!(texts(p)[1], "Beta");
        assert_eq!(p["lines"][1]["data"], "item:b");
        assert_eq!(p["lines"][0]["markup"], true);
    }

    #[test]
    fn a_running_run_is_drawn_as_running_for_n_seconds_from_its_started_property() {
        use manifold_domains::commands::{DOMAIN, TYPE_INVOCATION, prop};
        let run = |state: &str, started: u64, detail: &str| {
            let mut i = Item::new("run:x", DOMAIN, TYPE_INVOCATION, "sleep 30");
            i.subtitle = Some(detail.into());
            i.properties.insert(prop::STATE.into(), state.into());
            i.properties.insert(prop::STARTED.into(), started.into());
            i
        };
        let mut f = Frontend::new();
        f.clock = || 1_000_012;
        f.start();
        let outs = f.daemon(results(
            1,
            vec![
                run("running", 1_000_000, "running"),
                run("exited", 1_000_000, "exited (0)"),
            ],
            true,
            None,
        ));
        let p = page(&outs);
        assert_eq!(tag(p, 0), "invocation · running for 12 s");
        assert_eq!(
            tag(p, 1),
            "invocation · exited (0)",
            "an ended run keeps its own text"
        );
        // Inside a scope the tag is the detail alone, and says the same.
        assert_eq!(
            shown_detail(&run("running", 1_000_000, "running"), 1_000_012).as_deref(),
            Some("running for 12 s")
        );
    }

    #[test]
    fn a_pages_status_row_and_a_remembered_command_read_as_they_did_before_the_clock_left_the_items()
     {
        use manifold_domains::commands::{DOMAIN, TYPE_COMMAND, TYPE_OUTPUT_LINE, prop};
        // The daemon's items say "running" and carry numbers; this frontend
        // writes "running for 12 s" and "run 3 min ago" from them.
        let mut status = Item::new("run:x#status", DOMAIN, TYPE_OUTPUT_LINE, "running");
        status.subtitle = Some("$ sleep 30".into());
        status
            .properties
            .insert(prop::STATE.into(), "running".into());
        status
            .properties
            .insert(prop::STARTED.into(), 1_000_000.into());
        let mut ended = Item::new(
            "run:x#status",
            DOMAIN,
            TYPE_OUTPUT_LINE,
            "exited (0) after 3 s",
        );
        ended.properties.insert(prop::STATE.into(), "exited".into());
        ended
            .properties
            .insert(prop::STARTED.into(), 1_000_000.into());
        let mut old = Item::new("command:ls", DOMAIN, TYPE_COMMAND, "ls");
        old.properties
            .insert(prop::LAST.into(), (1_000_012u64 - 190).into());
        assert_eq!(shown_label(&status, 1_000_012), "running for 12 s");
        assert_eq!(shown_label(&ended, 1_000_012), "exited (0) after 3 s");
        assert_eq!(shown_label(&old, 1_000_012), "ls");
        assert_eq!(
            shown_detail(&old, 1_000_012).as_deref(),
            Some("run 3 min ago")
        );
        let mut f = Frontend::new();
        f.clock = || 1_000_012;
        f.start();
        let outs = f.daemon(results(1, vec![status, ended, old], true, None));
        let p = page(&outs);
        assert_eq!(texts(p)[0], "running for 12 s");
        assert_eq!(texts(p)[1], "exited (0) after 3 s");
        assert_eq!(tag(p, 2), "command · run 3 min ago");
    }

    #[test]
    fn typing_supersedes_the_query_and_stale_results_are_dropped() {
        let mut f = shown();
        let outs = f.event(Event::Input("al".into()));
        assert_eq!(query(&outs), (2, "al".into(), None));
        // The old page stays until something for the new query arrives.
        assert!(!outs.iter().any(|o| matches!(o, Out::Page(_))));
        // A late answer to generation 1 changes nothing.
        assert!(
            f.daemon(results(1, vec![item("z", "Zed")], true, None))
                .is_empty()
        );
        let outs = f.event(Event::Input("alp".into()));
        assert_eq!(query(&outs).0, 3);
        let outs = f.daemon(results(3, vec![item("a.desktop", "Alpha")], true, None));
        assert_eq!(
            texts(page(&outs)),
            ["Alpha"],
            "old rows are replaced, not mixed in"
        );
        // The same text again is not a new question.
        assert!(f.event(Event::Input("alp".into())).is_empty());
    }

    #[test]
    fn a_snapshot_replaces_the_page_as_sent_and_partial_is_said() {
        let mut f = Frontend::new();
        f.start();
        let outs = f.daemon(results(1, vec![item("a", "Alpha")], false, None));
        assert_eq!(texts(page(&outs)), ["Alpha"]);
        // The next snapshot is the whole list, in the daemon's order: shown as
        // it came, even when that is not alphabetical.
        let outs = f.daemon(results(
            1,
            vec![item("z", "Zed"), item("f", "File"), item("a", "Alpha")],
            false,
            None,
        ));
        assert_eq!(texts(page(&outs)), ["Zed", "File", "Alpha"]);
        let outs = f.daemon(Response::Results {
            generation: 1,
            items: None,
            ranks: Vec::new(),
            partial: true,
            done: true,
            parent: None,
            scope: None,
        });
        assert!(
            page(&outs)["message"]
                .as_str()
                .unwrap()
                .contains("more results")
        );
    }

    #[test]
    fn a_closing_message_that_changes_nothing_does_not_redraw_the_page() {
        let mut f = Frontend::new();
        f.start();
        let outs = f.daemon(results(1, vec![item("a", "Alpha")], false, None));
        assert_eq!(texts(page(&outs)), ["Alpha"]);
        // The end of the query adds no list and nothing else: no page.
        assert!(f.daemon(end(1, None)).is_empty());
        // But when the end says something the page shows (partial results),
        // the page is sent.
        let mut g = Frontend::new();
        g.start();
        g.daemon(results(1, vec![item("a", "Alpha")], false, None));
        let outs = g.daemon(Response::Results {
            generation: 1,
            items: None,
            ranks: Vec::new(),
            partial: true,
            done: true,
            parent: None,
            scope: None,
        });
        assert!(
            page(&outs)["message"]
                .as_str()
                .unwrap()
                .contains("more results")
        );
    }

    #[test]
    fn a_row_acts_on_the_item_the_user_saw_even_if_the_list_moved() {
        let mut f = Frontend::new();
        f.start();
        f.daemon(results(
            1,
            vec![item("a", "Alpha"), item("b", "Beta")],
            false,
            None,
        ));
        let seen = key(&f, 1); // the user is looking at Beta
        // A new snapshot puts Beta first and drops Alpha.
        f.daemon(results(
            1,
            vec![item("b", "Beta"), item("c", "Gamma")],
            false,
            None,
        ));
        let (_, id, _) = act(&f.event(Event::Select(Some(seen))));
        assert_eq!(id, "b", "by id, not by position");
        // An id that is no longer listed is ignored.
        assert!(f.event(Event::Select(Some("item:a".into()))).is_empty());
    }

    fn scoped(generation: u64, label: Option<&str>) -> Response {
        Response::Results {
            generation,
            items: None,
            ranks: Vec::new(),
            partial: false,
            done: true,
            parent: None,
            scope: label.map(|l| manifold_core::protocol::ScopeRef {
                id: "commands:prompt".into(),
                label: l.into(),
            }),
        }
    }

    #[test]
    fn the_prompt_names_the_scope_the_daemon_says_the_query_is_in() {
        let mut f = Frontend::new();
        f.start();
        // Typing a prefix: the final results say where the query ran.
        f.event(Event::Input(">ec".into()));
        let outs = f.daemon(scoped(2, Some("Run a command")));
        assert_eq!(page(&outs)["prompt"], "Run a command");
        // Deleting the prefix: a query with no scope puts the usual prompt back.
        f.event(Event::Input("ec".into()));
        let outs = f.daemon(scoped(3, None));
        assert_eq!(page(&outs)["prompt"], PROMPT);
        // The label is used while browsing inside a scope too, not the raw id.
        let mut f = shown();
        f.view = View::Inside("run:1".into());
        let outs = f.reset_text();
        assert_eq!(page(&outs)["prompt"], "run:1", "until the daemon says");
        let g = f.generation;
        let outs = f.daemon(scoped(g, Some("echo hi")));
        assert_eq!(page(&outs)["prompt"], "echo hi");
    }

    #[test]
    fn enter_runs_the_default_action_and_closes_when_it_is_done() {
        let mut f = shown();
        let outs = f.event(Event::Select(Some(key(&f, 1))));
        let (id, item, action) = act(&outs);
        assert_eq!((item.as_str(), action), ("b.desktop", None));
        let outs = f.daemon(Response::ActResult {
            id,
            ok: true,
            error: None,
            browse: None,
        });
        assert_eq!(outs, [Out::Exit]);
    }

    #[test]
    fn enter_uses_the_highlighted_row_when_rofi_names_none() {
        let mut f = shown();
        f.event(Event::Active(key(&f, 1)));
        assert_eq!(act(&f.event(Event::Select(None))).1, "b.desktop");
    }

    #[test]
    fn a_failed_action_is_shown_not_fatal() {
        let mut f = shown();
        let (id, ..) = act(&f.event(Event::Select(Some(key(&f, 0)))));
        let outs = f.daemon(Response::ActResult {
            id,
            ok: false,
            error: Some("nothing can carry out 'launch' right now".into()),
            browse: None,
        });
        assert!(!outs.contains(&Out::Exit));
        assert!(
            page(&outs)["message"]
                .as_str()
                .unwrap()
                .contains("nothing can carry out")
        );
        assert_eq!(texts(page(&outs)).len(), 2, "the list is still there");
    }

    fn enter_folder(f: &mut Frontend) {
        let (id, ..) = act(&f.event(Event::Select(Some(key(f, 0)))));
        let outs = f.daemon(Response::ActResult {
            id,
            ok: true,
            error: None,
            browse: Some("/home/me/Projects".into()),
        });
        assert_eq!(
            query(&outs),
            (2, String::new(), Some("/home/me/Projects".into()))
        );
        let p = page(&outs);
        assert_eq!(p["prompt"], "/home/me/Projects");
        assert_eq!(p["input"], "", "the entry box is cleared");
    }

    /// A frontend that has shown results for `typed`, as rofi would after
    /// the user typed it.
    fn typed(text: &str) -> Frontend {
        let mut f = shown();
        f.event(Event::Input(text.into()));
        let g = f.generation;
        f.daemon(results(
            g,
            vec![item("a.desktop", "Alpha"), item("b.desktop", "Beta")],
            true,
            None,
        ));
        f
    }

    fn browse(f: &mut Frontend, to: &str) -> Vec<Out> {
        let (id, ..) = act(&f.event(Event::Select(Some(key(f, 0)))));
        f.daemon(Response::ActResult {
            id,
            ok: true,
            error: None,
            browse: Some(to.into()),
        })
    }

    #[test]
    fn every_new_page_empties_the_entry_box() {
        // After a Browse outcome (an output page, a folder): input is "".
        let mut f = typed("> df -h");
        let outs = browse(&mut f, "run:1");
        assert_eq!(page(&outs)["input"], "", "browse");
        assert_eq!(query(&outs).1, "", "and the query is for nothing typed");

        // The actions page.
        let mut f = typed("alp");
        let outs = f.event(Event::Key(1, Some(key(&f, 0))));
        assert_eq!(page(&outs)["input"], "", "actions page");
        // Back from it.
        let outs = f.event(Event::Select(Some(key(&f, 0))));
        assert_eq!(page(&outs)["input"], "", "back");

        // ".." and "← search" inside a folder.
        let mut f = typed("proj");
        browse(&mut f, "/home/me/Projects");
        let g = f.generation;
        f.daemon(end(g, Some("/home/me")));
        f.event(Event::Input("x".into()));
        let g = f.generation;
        f.daemon(end(g, Some("/home/me")));
        let outs = f.event(Event::Select(Some(key(&f, 0))));
        assert_eq!(page(&outs)["input"], "", "..");
    }

    #[test]
    fn the_old_text_coming_back_after_a_new_page_is_not_a_search() {
        // rofi puts the old text back after the page and reports it as typed.
        let mut f = typed("> df -h");
        browse(&mut f, "run:1");
        let before = f.generation;
        let outs = f.event(Event::Input("> df -h".into()));
        assert_eq!(f.generation, before, "no new query");
        assert!(outs.iter().all(|o| !matches!(o, Out::Send(_))));
        assert_eq!(page(&outs)["input"], "", "the box is emptied again");
        // Only once: the same text again is the user typing it.
        let outs = f.event(Event::Input("> df -h".into()));
        assert_eq!(query(&outs).1, "> df -h");
    }

    #[test]
    fn rofi_reporting_the_empty_box_first_does_not_hide_the_old_text_coming_back() {
        let mut f = typed("zeta");
        browse(&mut f, "/home/me/Projects");
        assert!(f.event(Event::Input(String::new())).is_empty());
        let before = f.generation;
        let outs = f.event(Event::Input("zeta".into()));
        assert_eq!(f.generation, before);
        assert_eq!(page(&outs)["input"], "");
    }

    #[test]
    fn typing_something_else_after_a_new_page_is_a_search_and_forgets_the_old_text() {
        let mut f = typed("zeta");
        browse(&mut f, "/home/me/Projects");
        let outs = f.event(Event::Input("q".into()));
        assert_eq!(query(&outs).1, "q");
        // The old text typed later is just text.
        let outs = f.event(Event::Input("zeta".into()));
        assert_eq!(query(&outs).1, "zeta");
    }

    #[test]
    fn entering_a_folder_browses_it_and_dot_dot_goes_up() {
        let mut f = shown();
        enter_folder(&mut f);
        // Until the query finishes there is no way up to show.
        let outs = f.daemon(results(
            2,
            vec![item("/home/me/Projects/x", "x")],
            false,
            None,
        ));
        assert_eq!(texts(page(&outs)), ["x"]);
        let outs = f.daemon(end(2, Some("/home/me")));
        assert_eq!(texts(page(&outs)), ["x", ".."]);
        // Typing filters inside the folder.
        assert_eq!(
            query(&f.event(Event::Input("x".into()))),
            (3, "x".into(), Some("/home/me/Projects".into()))
        );
        f.daemon(results(
            3,
            vec![item("/home/me/Projects/x", "x")],
            true,
            Some("/home/me"),
        ));
        // Enter on ".." looks in the parent.
        let outs = f.event(Event::Select(Some(key(&f, 1))));
        assert_eq!(query(&outs).2.as_deref(), Some("/home/me"));
        assert_eq!(page(&outs)["prompt"], "/home/me");
    }

    #[test]
    fn with_no_parent_the_last_row_goes_back_to_search() {
        let mut f = shown();
        enter_folder(&mut f);
        let outs = f.daemon(end(2, None));
        assert_eq!(texts(page(&outs)), ["← search"]);
        let outs = f.event(Event::Select(Some(key(&f, 0))));
        assert_eq!(query(&outs).2, None);
        assert_eq!(page(&outs)["prompt"], PROMPT);
    }

    #[test]
    fn alt_return_lists_the_items_actions_and_choosing_one_runs_it() {
        let mut f = shown();
        let outs = f.event(Event::Key(1, Some(key(&f, 1))));
        let p = page(&outs);
        assert_eq!(p["prompt"], "Beta");
        assert_eq!(texts(p), ["← back", "Launch", "New window"]);
        // Typing here changes nothing: it is not a search box now.
        assert!(f.event(Event::Input("zzz".into())).is_empty());
        let (_, item, action) = act(&f.event(Event::Select(Some(key(&f, 2)))));
        assert_eq!(
            (item.as_str(), action.as_deref()),
            ("b.desktop", Some("action:new"))
        );
    }

    #[test]
    fn the_actions_page_lists_the_relations_when_the_daemon_has_said_them() {
        let mut f = shown();
        let outs = f.event(Event::Key(1, Some(key(&f, 1))));
        // The page is up at once, and the relations are asked for.
        assert_eq!(texts(page(&outs)), ["← back", "Launch", "New window"]);
        let Some(Out::Send(Request::Relations { id, item: of })) = outs.get(1).cloned() else {
            panic!("no relations request in {outs:?}");
        };
        assert_eq!(of, "b.desktop");
        // An answer for something else changes nothing.
        assert!(
            f.daemon(Response::Relations {
                id: id + 9,
                relations: Some(vec![])
            })
            .is_empty()
        );
        let info = |name: &str, label: &str| RelationInfo {
            name: name.into(),
            label: label.into(),
            kind: "queried".into(),
        };
        let outs = f.daemon(Response::Relations {
            id,
            relations: Some(vec![
                info("folder", "Folder"),
                info("open-with", "Open with"),
            ]),
        });
        assert_eq!(
            texts(page(&outs)),
            ["← back", "Launch", "New window", "→ Folder", "→ Open with"]
        );

        // Choosing one asks the daemon for what it leads to, from this item.
        let outs = f.event(Event::Select(Some(key(&f, 3))));
        let q = outs
            .iter()
            .find_map(|o| match o {
                Out::Send(Request::Query {
                    scope, relation, ..
                }) => Some((scope.clone(), relation.clone())),
                _ => None,
            })
            .expect("a query");
        assert_eq!(q, (Some("b.desktop".into()), Some("folder".into())));
        assert_eq!(page(&outs)["prompt"], "Beta → Folder");
        let g = f.generation;
        let outs = f.daemon(results(g, vec![item("a.desktop", "Alpha")], true, None));
        assert_eq!(texts(page(&outs)), ["Alpha", "← back"]);

        // Typing narrows it, still by the relation.
        let outs = f.event(Event::Input("al".into()));
        assert!(matches!(
            outs.last(),
            Some(Out::Send(Request::Query { relation: Some(r), text, .. })) if r == "folder" && text == "al"
        ));

        // Picking an item acts on it with its default action.
        let g = f.generation;
        f.daemon(results(g, vec![item("a.desktop", "Alpha")], true, None));
        let (_, picked, action) = act(&f.event(Event::Select(Some(key(&f, 0)))));
        assert_eq!((picked.as_str(), action), ("a.desktop", None));

        // Back goes to the actions page of the item we started from.
        let outs = f.event(Event::Select(Some("back".into())));
        assert_eq!(page(&outs)["prompt"], "Beta");
    }

    #[test]
    fn an_action_on_a_pair_opens_the_choices_and_the_pick_acts_on_the_pair() {
        let mut f = Frontend::new();
        f.start();
        let mut doc = Item::new("/d/a.md", "files", "file", "a.md");
        doc.actions = vec![
            Action::new("open", "Open").as_default(),
            Action::new("open-with", "Open with…").with_relation("open-with"),
        ];
        f.daemon(results(1, vec![doc], true, None));
        let outs = f.event(Event::Key(1, Some(key(&f, 0))));
        let Some(Out::Send(Request::Relations { id, .. })) = outs.get(1).cloned() else {
            panic!("no request");
        };
        // The relation is already the action's row: it is not listed twice.
        let info = RelationInfo {
            name: "open-with".into(),
            label: "Open with".into(),
            kind: "queried".into(),
        };
        let outs = f.daemon(Response::Relations {
            id,
            relations: Some(vec![info]),
        });
        assert_eq!(texts(page(&outs)), ["← back", "Open", "Open with…"]);

        // Choosing the action lists the apps, asked of the daemon as a relation.
        let outs = f.event(Event::Select(Some(key(&f, 2))));
        let asked = outs.iter().find_map(|o| match o {
            Out::Send(Request::Query {
                scope, relation, ..
            }) => Some((scope.clone(), relation.clone())),
            _ => None,
        });
        assert_eq!(
            asked,
            Some((Some("/d/a.md".into()), Some("open-with".into())))
        );
        assert_eq!(page(&outs)["prompt"], "a.md → Open with…");
        let g = f.generation;
        f.daemon(results(g, vec![item("zed.desktop", "Zed")], true, None));

        // Picking one acts on the file with the action and the app as `with`.
        let outs = f.event(Event::Select(Some(key(&f, 0))));
        let sent = outs.iter().find_map(|o| match o {
            Out::Send(Request::Act {
                item, action, with, ..
            }) => Some((item.clone(), action.clone(), with.clone())),
            _ => None,
        });
        assert_eq!(
            sent,
            Some((
                "/d/a.md".into(),
                Some("open-with".into()),
                Some("zed.desktop".into())
            ))
        );
    }

    #[test]
    fn a_relations_answer_that_arrives_after_leaving_the_page_is_ignored() {
        let mut f = shown();
        let outs = f.event(Event::Key(1, Some(key(&f, 1))));
        let Some(Out::Send(Request::Relations { id, .. })) = outs.get(1).cloned() else {
            panic!("no request");
        };
        f.event(Event::Select(Some(key(&f, 0))));
        let info = RelationInfo {
            name: "x".into(),
            label: "X".into(),
            kind: "stored".into(),
        };
        assert!(
            f.daemon(Response::Relations {
                id,
                relations: Some(vec![info])
            })
            .is_empty()
        );
    }

    #[test]
    fn back_from_the_actions_page_returns_to_the_list() {
        let mut f = shown();
        f.event(Event::Key(1, Some(key(&f, 0))));
        let outs = f.event(Event::Select(Some(key(&f, 0))));
        assert_eq!(query(&outs), (2, String::new(), None));
        let outs = f.daemon(results(2, vec![item("a.desktop", "Alpha")], true, None));
        assert_eq!(texts(page(&outs)), ["Alpha"]);
    }

    #[test]
    fn other_custom_keys_and_unknown_rows_do_nothing() {
        let mut f = shown();
        assert!(f.event(Event::Key(2, Some(key(&f, 0)))).is_empty());
        assert!(f.event(Event::Select(Some("item:gone".into()))).is_empty());
        let mut none = Item::new("n", "x", "y", "No actions");
        none.actions.clear();
        let mut g = Frontend::new();
        g.start();
        g.daemon(results(1, vec![none], true, None));
        let outs = g.event(Event::Key(1, Some(key(&g, 0))));
        assert!(
            page(&outs)["message"]
                .as_str()
                .unwrap()
                .contains("no actions")
        );
    }

    #[test]
    fn a_daemon_error_is_shown_on_the_page() {
        let mut f = shown();
        let outs = f.daemon(Response::Error {
            id: None,
            generation: Some(1),
            watch: None,
            message: "bad <thing>".into(),
        });
        assert_eq!(page(&outs)["message"], "bad &lt;thing&gt;");
    }

    #[test]
    fn an_error_for_the_current_query_ends_it_and_silence_gives_up_with_a_message() {
        let mut f = Frontend::new();
        f.start();
        assert!(f.in_flight(), "the first query is waiting for the daemon");
        f.daemon(Response::Error {
            id: None,
            generation: Some(1),
            watch: None,
            message: "unknown scope 'x'".into(),
        });
        assert!(!f.in_flight(), "an error for the query ends it");

        let mut f = Frontend::new();
        f.start();
        let outs = f.stalled("The daemon has not answered for 10 s.".into());
        assert!(!f.in_flight());
        assert!(
            page(&outs)["message"]
                .as_str()
                .unwrap()
                .contains("has not answered")
        );
    }
}
