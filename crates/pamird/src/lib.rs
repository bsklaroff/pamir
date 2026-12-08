//! pamird, the only writer of a node's state. It serves the API, holds
//! Pamir's config, runs pods through containerd, keeps the netwall, and serves
//! the image API. It runs as root, and `pamir daemon` runs it.
//!
//! It joins its two halves, the `pamir-control` and `pamir-worker` crates,
//! by an in-memory pipe that carries the protocol a remote node's
//! connection would, so neither calls into the other.

use std::{convert::Infallible, process::ExitCode};

use tracing::info;

/// Runs pamird until it is asked to stop.
pub fn run() -> ExitCode {
    pamir_service_lifecycle::run(|service| async move {
        info!(version = env!("CARGO_PKG_VERSION"), "started");
        service.ready();
        info!("ready");
        service.stop().requested().await;
        Ok::<(), Infallible>(())
    })
}
