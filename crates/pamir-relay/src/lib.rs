//! The relay carries every connection to and from pods, and writes what
//! their containers print. It decides each connection from the state files
//! pamird writes under `/run/pamir/relay` and never asks pamird anything, so
//! connections outlive pamird's restarts.
//!
//! It reads a header from pods no one trusts, so it runs as a user of its
//! own with `CAP_SYS_RESOURCE` alone. `pamir relay` runs it.

use std::process::ExitCode;

/// Runs the relay until it ends.
#[expect(clippy::print_stderr, reason = "a stub, which has no log to write to")]
pub fn run() -> ExitCode {
    eprintln!(concat!(env!("CARGO_PKG_NAME"), " is not built yet"));
    ExitCode::FAILURE
}
