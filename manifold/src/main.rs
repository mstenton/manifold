//! `manifold`: the daemon (`manifold daemon`) and its command-line client.
//! Every other subcommand is a client; the first one starts the daemon.

mod connect;
mod daemon;
mod frontend;
mod identity;
mod output;
mod paths;
mod rofi;
mod signals;
mod watch;

use clap::{Parser, Subcommand, ValueEnum};
use std::process::ExitCode;

/// One shared meaning for the things on your desktop.
///
/// The wire protocol and every --json output are UNSTABLE until 1.0.
/// The shapes of `watch --json`, for `watch --help`: one JSON object per line.
const WATCH_JSON: &str = r#"JSON events (with --json, one object per line on stdout):
  {"event":"changed","seq":N,"id":"...","item":{...}}   an item is new, or its
        value changed; "rank" is added for a ranked query's items
  {"event":"removed","seq":N,"id":"..."}                an item is gone
  {"event":"order","seq":N,"ids":["...",...]}           a query watch: the list's
        order, best first, when it changed
  {"event":"partial","seq":N,"partial":true|false}      the answer is (no longer)
        a shortlist of what matched
  {"event":"disconnected","reason":"..."}               the daemon was lost;
        a new connection is being made
  {"event":"reconnected"}                               connected again; what
        was watched is sent afresh (changed/removed lines) before more changes
  {"event":"error","message":"..."}                     the watch cannot go on;
        the command then exits with status 1

"seq" counts the watch's updates, from 1, and starts again after a reconnect.
Without --json, connection events go to stderr and stdout holds the items only."#;

#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Machine-readable output (unstable until 1.0).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the service in the foreground. Clients start it for you.
    Daemon,
    /// What is running.
    Status,
    /// The rofi-blocks frontend. rofi starts this; see scripts/manifold-rofi.
    Rofi,
    /// Re-read init.lua and rebuild without restarting the daemon.
    Reload,
    /// What was found, what is missing, and what that costs.
    Doctor,
    /// Everything in one domain (for example `manifold list apps`), in a
    /// stable order unless `--order ranked`.
    List {
        /// A domain name: apps or files.
        domain: String,
        /// Look inside this item (a folder path) instead of at the top.
        #[arg(long = "in", value_name = "ITEM")]
        scope: Option<String>,
        /// Only what matches these words.
        text: Vec<String>,
        /// `stable` (the default): scope's own layout, then domain, then id;
        /// reads no usage. `ranked`: best match first, by use and weight.
        #[arg(long, value_enum, default_value = "stable")]
        order: OrderArg,
        /// With `--order ranked`: say why each result is where it is.
        #[arg(long)]
        explain: bool,
    },
    /// Search every domain.
    Search {
        /// What to look for; several words are joined.
        #[arg(required_unless_present = "relation")]
        query: Vec<String>,
        /// Look inside this item (a prefix is one way to name it; see
        /// `manifold scopes`). The words then filter what is inside.
        #[arg(long, value_name = "ITEM")]
        scope: Option<String>,
        /// With `--scope`: follow this relation from that item instead of
        /// looking inside it (`manifold related ITEM` lists them).
        #[arg(long, value_name = "NAME", requires = "scope")]
        relation: Option<String>,
        /// Only providers of this domain.
        #[arg(long)]
        domain: Option<String>,
        /// `stable` (the default): domain, then id, and no usage is read.
        /// `ranked`: best match first, by use and weight.
        #[arg(long, value_enum, default_value = "stable")]
        order: OrderArg,
        /// Say why each result is where it is: its match class and the parts
        /// of its score (needs `--order ranked`). With `--json`, the parts
        /// are in each item's `rank`.
        #[arg(long)]
        explain: bool,
        /// Match the words exactly as typed: a prefix such as `>` at the start
        /// is not expanded into a scope. (`search '>echo hi'` and
        /// `search --scope <prompt> 'echo hi'` are the same query; this is the
        /// third: the characters `>echo hi`.)
        #[arg(long)]
        literal: bool,
    },
    /// Keep a question open and print what changes: item ids, or a query.
    /// With `--json`, one line per change, each naming its id.
    ///
    /// The first lines are everything there is now; after that only what
    /// changes (a value, an item appearing or going away). Ctrl-C ends it. If
    /// the daemon restarts or hangs, it says so, reconnects and goes on.
    #[command(after_long_help = WATCH_JSON)]
    Watch {
        /// Item ids to watch (from `list` or `search`).
        #[arg(conflicts_with_all = ["query", "domain", "scope"])]
        ids: Vec<String>,
        /// Watch a query instead: these words (none is fine with `--domain`).
        #[arg(long, num_args = 0.., value_name = "WORDS")]
        query: Option<Vec<String>>,
        /// With a query: only providers of this domain (apps, files, metrics...).
        #[arg(long)]
        domain: Option<String>,
        /// With a query: look inside this item.
        #[arg(long, value_name = "ITEM")]
        scope: Option<String>,
        /// With `--scope`: follow this relation from that item.
        #[arg(long, value_name = "NAME", requires = "scope")]
        relation: Option<String>,
        /// With a query: match the words exactly as typed (no prefix expansion).
        #[arg(long)]
        literal: bool,
        /// With a query: `stable` (the default) or `ranked`.
        #[arg(long, value_enum, default_value = "stable")]
        order: OrderArg,
        /// The slowest rate you need, for example 500ms or 2s (default 1s, at
        /// least 100ms). Changes closer together than this are sent as one.
        #[arg(long, value_name = "DURATION")]
        interval: Option<String>,
        /// How long without a word from the daemon counts as lost (default
        /// 10s, at least 3s: the daemon says it is alive every 2s).
        #[arg(long, value_name = "DURATION")]
        silence: Option<String>,
        /// With one item id: also its detail (content type, image size, ...).
        /// The listed item comes first; the detail arrives as a change once it
        /// has been read.
        #[arg(long)]
        detail: bool,
    },
    /// One item by id, with its actions.
    Item {
        /// An item id from `list` or `search`.
        id: String,
        /// Also read what costs a read to find out (a file's content type,
        /// an image's size). Waits for it.
        #[arg(long)]
        detail: bool,
    },
    /// What an item leads to. With no name, lists the item's relations (name,
    /// label, stored or queried); with one, follows it and lists the items.
    Related {
        /// An item id from `list` or `search`.
        id: String,
        /// A relation name from the list, for example `folder`.
        name: Option<String>,
        /// Only what matches these words.
        text: Vec<String>,
        /// `stable` (the default) or `ranked`.
        #[arg(long, value_enum, default_value = "stable")]
        order: OrderArg,
        /// With `--order ranked`: say why each result is where it is.
        #[arg(long)]
        explain: bool,
    },
    /// The prefix table: the text, the scope it names, who registered it.
    Prefixes,
    /// Places a query can be scoped to, without browsing.
    Scopes,
    /// Ask the daemon to exit (the next command starts a new one).
    Shutdown,
    /// Carry out an action on an item. Without an action, the item's default one.
    Act {
        /// An item id from `list` or `search`, for example firefox.desktop.
        item: String,
        /// An action id, for example launch.
        action: Option<String>,
        /// For an action on a pair (`open-with`): the second item, one of
        /// what `manifold related ITEM RELATION` lists.
        #[arg(long, value_name = "ITEM")]
        with: Option<String>,
    },
}

/// How a query wants its results ordered (see `manifold_core::Order`).
#[derive(Clone, Copy, ValueEnum)]
enum OrderArg {
    Stable,
    Ranked,
}

impl From<OrderArg> for manifold_core::Order {
    fn from(o: OrderArg) -> Self {
        match o {
            OrderArg::Stable => manifold_core::Order::Stable,
            OrderArg::Ranked => manifold_core::Order::Ranked,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Rust ignores SIGPIPE, so printing to a closed pipe (`manifold list |
    // head -1`) is an error that `println!` turns into a panic. A command-line
    // tool should just stop, quietly, as `ls` does. Not the daemon: it must
    // survive a client hanging up in the middle of a reply.
    if !matches!(cli.command, Command::Daemon) {
        // SAFETY: resetting a signal's disposition touches no Rust state.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("manifold: {message}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Daemon => daemon::run(),
        Command::Status => {
            let status = connect::connect()?.status().map_err(|e| e.to_string())?;
            output::status(&status, cli.json);
            Ok(())
        }
        Command::Doctor => {
            let mut checks = connect::connect()?.doctor().map_err(|e| e.to_string())?;
            checks.extend(frontend::checks());
            output::doctor(&checks, cli.json);
            Ok(())
        }
        Command::Rofi => rofi::run(),
        Command::Reload => {
            let result = connect::connect()?.reload().map_err(|e| e.to_string())?;
            output::reloaded(&result, cli.json);
            match result {
                Ok(()) => Ok(()),
                Err(_) if cli.json => Err(String::new()),
                Err(e) => Err(format!(
                    "reload failed, still running what was loaded before: {e}"
                )),
            }
        }
        Command::List {
            domain,
            scope,
            text,
            order,
            explain,
        } => {
            let mut client = connect::connect()?;
            client.set_order(order.into());
            client.set_explain(explain);
            let result = client
                .query_with(Some(&domain), scope.as_deref(), &text.join(" "))
                .map_err(|e| e.to_string())?;
            output::items(&result, cli.json, explain);
            Ok(())
        }
        Command::Search {
            query,
            scope,
            relation,
            domain,
            order,
            explain,
            literal,
        } => {
            let mut client = connect::connect()?;
            client.set_order(order.into());
            client.set_explain(explain);
            client.set_literal(literal);
            client.set_relation(relation.as_deref());
            let result = client
                .query_with(domain.as_deref(), scope.as_deref(), &query.join(" "))
                .map_err(|e| e.to_string())?;
            output::items(&result, cli.json, explain);
            Ok(())
        }
        Command::Watch {
            ids,
            query,
            domain,
            scope,
            relation,
            literal,
            order,
            interval,
            silence,
            detail,
        } => watch::run(
            watch::Args {
                ids,
                query,
                domain,
                scope,
                relation,
                literal,
                order: order.into(),
                interval,
                silence,
                detail,
            },
            cli.json,
        ),
        Command::Item { id, detail } => {
            let item = connect::connect()?
                .item_with(&id, detail)
                .map_err(|e| e.to_string())?;
            output::item(&id, item.as_ref(), cli.json);
            if item.is_some() {
                Ok(())
            } else if cli.json {
                Err(String::new())
            } else {
                Err(format!("no item has the id '{id}'"))
            }
        }
        Command::Related {
            id,
            name,
            text,
            order,
            explain,
        } => {
            let mut client = connect::connect()?;
            let Some(name) = name else {
                let relations = client.relations(&id).map_err(|e| e.to_string())?;
                output::relations(&id, relations.as_deref(), cli.json);
                return if relations.is_some() || cli.json {
                    Ok(())
                } else {
                    Err(format!("no item has the id '{id}'"))
                };
            };
            client.set_order(order.into());
            client.set_explain(explain);
            client.set_relation(Some(&name));
            let result = client
                .query_with(None, Some(&id), &text.join(" "))
                .map_err(|e| e.to_string())?;
            output::items(&result, cli.json, explain);
            Ok(())
        }
        Command::Prefixes => {
            let prefixes = connect::connect()?.prefixes().map_err(|e| e.to_string())?;
            output::prefixes(&prefixes, cli.json);
            Ok(())
        }
        Command::Scopes => {
            let scopes = connect::connect()?.scopes().map_err(|e| e.to_string())?;
            output::scopes(&scopes, cli.json);
            Ok(())
        }
        Command::Shutdown => connect::stop_daemon(),
        Command::Act { item, action, with } => {
            let outcome = connect::connect()?
                .act_with(
                    &item,
                    action.as_deref(),
                    with.as_deref(),
                    Some(manifold_core::Context::from_process()),
                )
                .map_err(|e| e.to_string())?;
            output::acted(&item, action.as_deref(), &outcome, cli.json);
            match outcome {
                Ok(_) => Ok(()),
                // In --json mode the error is already on stdout.
                Err(_) if cli.json => Err(String::new()),
                Err(e) => Err(e),
            }
        }
    }
}
