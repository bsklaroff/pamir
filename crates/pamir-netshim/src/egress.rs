//! Dialed connections, where the pod has an egress proxy. The pod's rules send
//! each TCP connection that is not for `127.0.0.0/8` to netshim's loopback
//! socket, and netshim reads where it was going, its first destination.
//! [`decide`] chooses how netshim serves the connection, as a plain function of
//! that destination and the names.

use std::{io, net::SocketAddrV4, num::NonZeroU16, rc::Rc};

use pamir_wire_protocol::frame::NetshimOpen;
use rustix::net::sockopt::ip_original_dst;
use tokio::{
    net::{TcpListener, TcpStream},
    task::spawn_local,
};

use crate::{Backoff, Shared, after_failed_accept, lookup, names::Names};

/// The port of a lookup, at any address.
const LOOKUP_PORT: u16 = 53;

/// The way netshim serves a dialed connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dialed {
    /// It closes the connection. No rule sent it, so a program dialed
    /// netshim's own port.
    Closed,
    /// It answers the lookups on the connection itself.
    Lookup,
    /// It opens a connection to the relay with this frame, for the pod's
    /// egress proxy.
    Proxied(NetshimOpen),
}

/// Decides what netshim does with a connection whose first destination was
/// `destination`, or could not be read.
pub fn decide(destination: Option<SocketAddrV4>, names: &Names) -> Dialed {
    let Some(destination) = destination else {
        return Dialed::Closed;
    };
    if destination.ip().is_loopback() {
        return Dialed::Closed;
    }
    if destination.port() == LOOKUP_PORT {
        return Dialed::Lookup;
    }
    let Some(port) = NonZeroU16::new(destination.port()) else {
        return Dialed::Closed;
    };
    Dialed::Proxied(NetshimOpen::EgressProxy {
        address: *destination.ip(),
        port,
        name: names.name(*destination.ip()).cloned(),
    })
}

/// Takes each dialed connection. Returns once the socket has failed for good.
pub(crate) async fn serve(shared: &Rc<Shared>, listener: TcpListener) -> io::Error {
    let mut backoff = Backoff::default();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                backoff.succeeded();
                spawn_local(dialed(Rc::clone(shared), stream));
            }
            Err(error) => {
                if let Err(error) = after_failed_accept(error, &mut backoff).await {
                    return error;
                }
            }
        }
    }
}

/// Serves one dialed connection.
async fn dialed(shared: Rc<Shared>, stream: TcpStream) {
    let _unset = stream.set_nodelay(true);
    let destination = ip_original_dst(&stream).ok();
    let decided = match &shared.names {
        Some(names) => decide(destination, &names.borrow()),
        None => Dialed::Closed,
    };
    match decided {
        Dialed::Closed => {}
        Dialed::Lookup => lookup::serve_stream(&stream, |name| shared.address(name)).await,
        Dialed::Proxied(frame) => shared.open_to_relay(stream, frame).await,
    }
}
