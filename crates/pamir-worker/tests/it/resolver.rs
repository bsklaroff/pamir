use std::{
    error::Error,
    io, mem,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    thread,
};

use insta::assert_snapshot;
use pamir_netwall::{ResolverSockets, receive_sockets};
use pamir_relay_api::SCHEMA_HASH;
use pamir_service_lifecycle::socket::bind;
use pamir_worker::resolver::serve;
use rustix::net::sockopt::{socket_acceptconn, socket_type};
use tempfile::tempdir;
use tokio::{spawn, sync::oneshot};
use tracing::subscriber::set_default;

use crate::logged::Logged;

/// The exchange on a unix socket in a temporary directory, with the test as
/// the relay and a making function that binds two ordinary sockets. The
/// two descriptors arrive, a datagram socket and then a listening one. A
/// making that fails gives a closed connection and no descriptor, and its
/// reason is logged, once for two of them, since the relay may ask without end.
#[tokio::test(flavor = "current_thread")]
async fn hands_the_sockets_over() -> Result<(), Box<dyn Error>> {
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let directory = tempdir()?;
    let path = directory.path().join("resolver.sock");
    let listener = bind(&path, 0o660, None)?;
    // The first making binds two sockets, and the second fails, as where
    // the netwall's namespace is gone.
    let mut first = true;
    let make = move || -> io::Result<ResolverSockets> {
        if mem::take(&mut first) {
            Ok(ResolverSockets {
                datagram: UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?.into(),
                listening: TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.into(),
            })
        } else {
            Err(io::Error::other("the netwall is not there"))
        }
    };
    let (answer, answered) = oneshot::channel();
    thread::Builder::new().spawn(move || {
        let ask = || -> Result<String, String> {
            let connection = UnixStream::connect(&path).map_err(|error| error.to_string())?;
            match receive_sockets(connection.as_fd(), &SCHEMA_HASH) {
                Ok(sockets) => {
                    let describe = |socket: &OwnedFd| -> Result<String, String> {
                        let kind = socket_type(socket).map_err(|error| error.to_string())?;
                        let listening =
                            socket_acceptconn(socket).map_err(|error| error.to_string())?;
                        Ok(format!("{kind:?}, listening {listening}"))
                    };
                    Ok(format!(
                        "first {}; second {}",
                        describe(&sockets.datagram)?,
                        describe(&sockets.listening)?
                    ))
                }
                Err(error) => Ok(format!("refused: {error}")),
            }
        };
        let asked = (|| -> Result<String, String> {
            let bound = ask()?;
            let failed = ask()?;
            let again = ask()?;
            Ok(format!(
                "the sockets bound: {bound}\nthe making failed: {failed}\nand again: {again}\n"
            ))
        })();
        let _ = answer.send(asked);
    })?;
    // The task runs on the test's thread, so the test's subscriber sees what
    // it logs.
    let served = spawn(serve(listener, make));
    let outcomes = answered.await??;
    served.abort();
    assert_snapshot!(format!("{outcomes}logged:\n{}", logged.text()?), @"
    the sockets bound: first SocketType(2), listening false; second SocketType(1), listening true
    the making failed: refused: pamird closed the connection without the sockets
    and again: refused: pamird closed the connection without the sockets
    logged:
     WARN pamir_worker::resolver: the resolver's sockets could not be bound: the netwall is not there held=0
    ");
    Ok(())
}
