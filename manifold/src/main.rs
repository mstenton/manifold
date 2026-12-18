//! `manifold`: the daemon (`manifold daemon`) and its command-line client.
//! Every other subcommand is a client; the first one starts the daemon.

mod connect;
mod daemon;
mod identity;
mod paths;

use clap::{Parser, Subcommand};
use manifold_core::protocol::{Check, CheckState, StatusInfo};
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
    /// What was found, what is missing, and what that costs.
    Doctor,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("manifold: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Daemon => daemon::run(),
        Command::Status => {
            let status = connect::connect()?.status().map_err(|e| e.to_string())?;
            print_status(&status, cli.json);
            Ok(())
        }
        Command::Doctor => {
            let checks = connect::connect()?.doctor().map_err(|e| e.to_string())?;
            print_doctor(&checks, cli.json);
            Ok(())
        }
    }
}

fn print_status(status: &StatusInfo, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(status).expect("status serialises")
        );
        return;
    }
    println!("manifold {} (daemon pid {})", status.version, status.pid);
    println!(
        "up {}s, {} connected client(s)",
        status.uptime_s, status.clients
    );
    if status.components.is_empty() {
        println!("components: none loaded");
    } else {
        for c in &status.components {
            println!("{:<11} {}", c.role, c.name);
        }
    }
}

fn print_doctor(checks: &[Check], json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(checks).expect("checks serialise")
        );
        return;
    }
    for check in checks {
        let tag = match check.state {
            CheckState::Ok => "ok",
            CheckState::Missing => "missing",
            CheckState::Degraded => "degraded",
        };
        println!("{tag:<9}{}: {}", check.name, check.detail);
        if let Some(cost) = &check.cost {
            println!("{:<9}costs: {cost}", "");
        }
    }
}
