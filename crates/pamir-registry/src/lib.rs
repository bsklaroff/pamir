//! The registry serves each namespace's registry over containerd's image
//! store. It reads what it may serve from the state files pamird writes under
//! `/run/pamir/registry`, and no pushed byte passes through pamird.
//!
//! It holds containerd's socket, so it runs as root, with no capability.
//! `pamir registry` runs it.

use std::process::ExitCode;

/// Runs the registry until it ends.
#[expect(clippy::print_stderr, reason = "a stub, which has no log to write to")]
pub fn run() -> ExitCode {
    eprintln!(concat!(env!("CARGO_PKG_NAME"), " is not built yet"));
    ExitCode::FAILURE
}
