//! pamird's side of the exchange of the resolver's sockets. The relay
//! connects to `/run/pamir/resolver.sock` when it comes to have an
//! `internet` pod, and pamird binds the two sockets in the netwall's
//! namespace, sends them in one message, and keeps no copy. A failure to
//! bind closes the connection with nothing sent.

use std::{io, os::fd::AsFd};

use pamir_netwall::{ResolverSockets, send_sockets};
use pamir_relay_api::SCHEMA_HASH;
use pamir_service_lifecycle::{LogLimit, socket::accept};
use tokio::net::UnixListener;
use tracing::warn;

/// A kind of failure, which the relay causes as often as it asks.
#[derive(PartialEq, Eq, Hash)]
enum Failure {
    Binding,
    Sending,
}

/// Serves the exchange: for each connection, makes the sockets with `make` and
/// sends them with the hash of the relay API's schema, so that the relay takes
/// them only from a pamird that can tell it things. The sockets are sent on the
/// connection as accepted, with no wait for it to be writable, since 32 bytes
/// and two descriptors never fill a new socket. They are dropped once sent. A
/// failure to make them closes the connection with nothing sent, and is logged,
/// and the service goes on. A relay asks again when it does not get its
/// sockets.
pub async fn serve(listener: UnixListener, mut make: impl FnMut() -> io::Result<ResolverSockets>) {
    let mut logged = LogLimit::new();
    let mut failed = LogLimit::new();
    loop {
        let connection = accept(&listener, &mut logged).await;
        match make() {
            Ok(sockets) => {
                if let Err(error) = send_sockets(connection.as_fd(), &SCHEMA_HASH, &sockets)
                    && let Some(held) = failed.log(Failure::Sending)
                {
                    warn!(held, "the resolver's sockets could not be sent: {error}");
                }
            }
            Err(error) => {
                if let Some(held) = failed.log(Failure::Binding) {
                    warn!(held, "the resolver's sockets could not be bound: {error}");
                }
            }
        }
    }
}
