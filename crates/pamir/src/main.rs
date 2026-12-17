//! `pamir`, Pamir's one program on a host. Its first argument names what it
//! does: `daemon` runs pamird, `relay` the relay, `registry` the registry, and
//! `install` sets the host up to run them. The commands an operator runs, as a
//! client of pamird's admin socket, `/run/pamir/admin.sock`, are its others.
//!
//! The three services are one file so that a release is one file, and no
//! two of them are of different versions on disk. Each is still a process
//! of its own, with its unit's user and confinement.

mod install;

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use pamir_netwall::{IdRange, Range, Requested, Uplinks};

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
    Daemon,
    /// Run the relay, as its unit does.
    Relay,
    /// Run the registry, as its unit does.
    Registry,
    /// Set this host up to run Pamir: write the services' units and
    /// pamird's settings, and start the services.
    Install {
        /// The directory the host's files are under.
        #[arg(long, value_name = "DIRECTORY", default_value = "/")]
        root: PathBuf,
        /// The node's range, a private /16 [default: the range in
        /// pamird.conf, or 10.250.0.0/16]
        #[arg(long, value_name = "PREFIX")]
        range: Option<Range>,
        /// The devices through which pods leave the host: `default`, for every
        /// device of a default route, or names separated by commas [default:
        /// the uplinks in pamird.conf, or `default`]
        #[arg(long, value_name = "DEVICES")]
        uplinks: Option<Uplinks>,
        /// The host's user and group ids into which pods' ids map, in whole
        /// blocks of 65,536, each beginning at a multiple of 65,536 [default:
        /// the id range in pamird.conf, or 2113929216-2130706431]
        #[arg(long, value_name = "FIRST-LAST")]
        id_range: Option<IdRange>,
        /// Whether the relay may bind a port below 1,024 [default: yes where
        /// the relay's drop-in for low ports is there, or no]
        #[arg(long, value_name = "YES_OR_NO", value_parser = yes_or_no_option)]
        low_ports: Option<bool>,
        /// Write the files, and name the commands that start, restart, and
        /// reload the services in place of running them
        #[arg(long)]
        no_start: bool,
    },
}

fn main() -> ExitCode {
    match Arguments::parse().command {
        Command::Daemon => pamird::run(),
        Command::Relay => pamir_relay::run(),
        Command::Registry => pamir_registry::run(),
        Command::Install {
            root,
            range,
            uplinks,
            id_range,
            low_ports,
            no_start,
        } => install::run(
            &root,
            &Requested {
                range,
                uplinks,
                id_range,
                low_ports,
            },
            !no_start,
        ),
    }
}

/// Reads `yes` or `no` for an option.
fn yes_or_no_option(value: &str) -> Result<bool, String> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(format!("`{value}` is neither `yes` nor `no`")),
    }
}
