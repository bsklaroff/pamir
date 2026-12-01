//! `pamir`, Pamir's one program on a host. Its first argument names what it
//! does: `daemon` runs pamird, `relay` the relay and `registry` the
//! registry, and `install` sets the host up to run them. The commands an
//! operator runs, as a client of pamird's admin socket,
//! `/run/pamir/admin.sock`, are its others.
//!
//! The three services are one file so that a release is one file, and no
//! two of them are of different versions on disk. Each is still a process
//! of its own, with its unit's user and confinement.

mod install;

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};

/// A small, fast, security-minded container orchestrator.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run pamird, the node's service, as its unit does.
    Daemon {
        #[command(subcommand)]
        command: Option<DaemonCommand>,
    },
    /// Run the relay, as its unit does.
    Relay,
    /// Run the registry, as its unit does.
    Registry,
    /// Set this host up to run Pamir, by writing the services' units.
    Install {
        /// The directory the host's files are under.
        #[arg(long, value_name = "DIRECTORY", default_value = "/")]
        root: PathBuf,
    },
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Make the floor's network namespace, as its unit does at boot.
    FloorInit,
}

fn main() -> ExitCode {
    match Arguments::parse().command {
        Command::Daemon { command: None } => pamird::run(),
        Command::Daemon {
            command: Some(DaemonCommand::FloorInit),
        } => pamird::floor_init(),
        Command::Relay => pamir_relay::run(),
        Command::Registry => pamir_registry::run(),
        Command::Install { root } => install::run(&root),
    }
}
