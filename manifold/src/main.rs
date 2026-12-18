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

use clap::{Parser, Subcommand};
use std::process::ExitCode;

/// One shared meaning for the things on your desktop.
///
/// The wire protocol and every --json output are UNSTABLE until 1.0.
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
    /// Everything in one domain, best first (for example `manifold list apps`).
    List {
        /// A domain name: apps or files.
        domain: String,
        /// Look inside this item (a folder path) instead of at the top.
        #[arg(long = "in", value_name = "ITEM")]
        scope: Option<String>,
    },
    /// Search every domain.
    Search {
        /// What to look for; several words are joined.
        #[arg(required = true)]
        query: Vec<String>,
        /// Say why each result is where it is: its match class and the parts
        /// of its score. With `--json`, the parts are in each item's `rank`.
        #[arg(long)]
        explain: bool,
    },
    /// Carry out an action on an item. Without an action, the item's default one.
    Act {
        /// An item id from `list` or `search`, for example firefox.desktop.
        item: String,
        /// An action id, for example launch.
        action: Option<String>,
    },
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
        Command::List { domain, scope } => {
            let result = connect::connect()?
                .query_with(Some(&domain), scope.as_deref(), "")
                .map_err(|e| e.to_string())?;
            output::items(&result, cli.json, false);
            Ok(())
        }
        Command::Search { query, explain } => {
            let mut client = connect::connect()?;
            client.set_explain(explain);
            let result = client.query(&query.join(" ")).map_err(|e| e.to_string())?;
            output::items(&result, cli.json, explain);
            Ok(())
        }
        Command::Act { item, action } => {
            let outcome = connect::connect()?
                .act_in(
                    &item,
                    action.as_deref(),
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
