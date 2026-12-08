//! Signals, turned into a request to stop that a service waits on.
//!
//! tokio installs a handler for `SIGTERM` and `SIGINT` and for no other
//! signal, and starts no thread for them. pamird waits for every child it
//! starts, so tokio never comes to handle `SIGCHLD` either. `SIGHUP` is left
//! as the kernel has it.

use std::{io, process};

use tokio::{
    select,
    signal::unix::{SignalKind, signal},
    spawn,
    sync::watch,
};
use tracing::{info, warn};

/// Resolves once the service has been asked to stop. Clones share one
/// request.
#[derive(Clone, Debug)]
pub struct Stop {
    requested: watch::Receiver<bool>,
}

impl Stop {
    pub(crate) fn new(requested: watch::Receiver<bool>) -> Stop {
        Stop { requested }
    }

    /// Waits for the request to stop.
    pub async fn requested(&mut self) {
        // The sender lives as long as the loop, so an error is the loop
        // ending, which is the end of the service too.
        let _ = self.requested.wait_for(|requested| *requested).await;
    }

    /// Whether the service has been asked to stop.
    pub fn is_requested(&self) -> bool {
        *self.requested.borrow()
    }
}

/// The outcome of a signal to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnSignal {
    /// Ask the service to stop.
    Stop,
    /// End the process now. systemd sends one signal and then `SIGKILL`, so
    /// a second is a person at a terminal who means it.
    ExitNow,
}

/// Decides from how many signals to stop came before this one.
pub(crate) fn on_signal(seen_before: u32) -> OnSignal {
    match seen_before {
        0 => OnSignal::Stop,
        _ => OnSignal::ExitNow,
    }
}

/// Catches `SIGTERM` and `SIGINT` for as long as the loop runs. The handlers
/// are in place when this returns, so a signal sent once a service is ready
/// is caught.
pub(crate) fn listen() -> io::Result<Stop> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (sender, requested) = watch::channel(false);
    spawn(async move {
        let mut seen = 0;
        loop {
            let name = select! {
                Some(()) = terminate.recv() => "SIGTERM",
                Some(()) = interrupt.recv() => "SIGINT",
                else => return,
            };
            match on_signal(seen) {
                OnSignal::Stop => {
                    info!("stopping, asked by {name}");
                    sender.send_replace(true);
                }
                OnSignal::ExitNow => {
                    warn!("stopping at once, asked a second time by {name}");
                    process::exit(1);
                }
            }
            seen += 1;
        }
    });
    Ok(Stop::new(requested))
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::on_signal;

    #[test]
    fn stops_once_and_then_exits() {
        assert_snapshot!(
            format!("{:?}, {:?}, {:?}", on_signal(0), on_signal(1), on_signal(2)),
            @"Stop, ExitNow, ExitNow"
        );
    }
}
