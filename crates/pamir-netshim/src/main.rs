//! netshim runs in a container of each pod that carries connections. It
//! binds the pod's sockets and imports, and moves their bytes to and from
//! the relay.
//!
//! It runs in every such pod, under gVisor where each system call is
//! costly, so it is built static and makes no system call while idle.

use std::process::ExitCode;

#[expect(clippy::print_stderr, reason = "a stub, which has no log to write to")]
fn main() -> ExitCode {
    eprintln!(concat!(env!("CARGO_PKG_NAME"), " is not built yet"));
    ExitCode::FAILURE
}
