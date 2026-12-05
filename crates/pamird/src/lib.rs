//! pamird, the only writer of a node's state. It serves the API, holds
//! Pamir's config, runs pods through containerd, keeps the floor, and serves
//! the image API. It runs as root, and `pamir daemon` runs it.
//!
//! It joins its two halves, the `pamir-control` and `pamir-worker` crates,
//! by an in-memory pipe that carries the protocol a remote node's
//! connection would, so neither calls into the other.

use std::process::ExitCode;

/// Runs pamird until it ends.
#[expect(clippy::print_stderr, reason = "a stub, which has no log to write to")]
pub fn run() -> ExitCode {
    eprintln!(concat!(env!("CARGO_PKG_NAME"), " is not built yet"));
    ExitCode::FAILURE
}

/// Makes the floor's network namespace, once at boot, which
/// `pamir daemon floor-init` runs.
#[expect(clippy::print_stderr, reason = "a stub, which has no log to write to")]
pub fn floor_init() -> ExitCode {
    eprintln!(concat!(env!("CARGO_PKG_NAME"), " is not built yet"));
    ExitCode::FAILURE
}
