//! The relay carries every connection to and from pods, and writes what
//! their containers print. It decides each connection from the state files
//! pamird writes under `/run/pamir/relay` and never asks pamird anything, so
//! connections outlive pamird's restarts.
//!
//! It reads a header from pods no one trusts, so it runs as a user of its
//! own with `CAP_SYS_RESOURCE` alone. `pamir relay` runs it.

use std::{convert::Infallible, process::ExitCode};

use tracing::info;

/// Runs the relay until it is asked to stop.
pub fn run() -> ExitCode {
    pamir_service_lifecycle::run(|service| async move {
        info!(version = env!("CARGO_PKG_VERSION"), "started");
        service.ready();
        info!("ready");
        service.stop().requested().await;
        Ok::<(), Infallible>(())
    })
}
