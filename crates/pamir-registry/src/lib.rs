//! The registry serves each namespace's registry over containerd's image
//! store. It reads what it may serve from the state files pamird writes under
//! `/run/pamir/registry`, and no pushed byte passes through pamird.
//!
//! It holds containerd's socket, so it runs as root, with no capability.
//! `pamir registry` runs it.

use std::{convert::Infallible, process::ExitCode};

use tracing::info;

/// Runs the registry until it is asked to stop.
pub fn run() -> ExitCode {
    pamir_service_lifecycle::run(|service| async move {
        info!(version = env!("CARGO_PKG_VERSION"), "started");
        service.ready();
        info!("ready");
        service.stop().requested().await;
        Ok::<(), Infallible>(())
    })
}
