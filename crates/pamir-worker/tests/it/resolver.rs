use std::{
    cell::RefCell,
    error::Error,
    fs::metadata,
    io, mem,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    rc::Rc,
    thread,
};

use insta::assert_snapshot;
use pamir_netwall::{ResolverSockets, receive_sockets};
use pamir_worker::resolver::{bind_listener, serve};
use rustix::net::sockopt::{socket_acceptconn, socket_type};
use tempfile::tempdir;
use tokio::task::{LocalSet, spawn_blocking, spawn_local};

/// The exchange on a unix socket in a temporary directory, with the test as
/// the relay and a making function that binds two ordinary sockets. The
/// version and two descriptors arrive, a datagram socket and then a
/// listening one. A making that fails gives a closed connection and no
/// descriptor, and its reason goes to the report. The socket is bound over
/// the stale ones a pamird that stopped leaves, at its path and at the path
/// it is bound under first.
#[tokio::test(flavor = "current_thread")]
async fn hands_the_sockets_over() -> Result<(), Box<dyn Error>> {
    LocalSet::new().run_until(exchange()).await
}

/// The exchange itself, run on a local set so the report may hold a cell.
async fn exchange() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("resolver.sock");
    let group = metadata(directory.path())?.gid();
    drop(UnixListener::bind(&path)?);
    drop(UnixListener::bind(
        directory.path().join("resolver.sock.new"),
    )?);
    let listener = bind_listener(&path, group)?;
    let mode = metadata(&path)?.permissions().mode() & 0o777;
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
    let relay = thread::spawn(move || -> Result<String, String> {
        let ask = || -> Result<String, String> {
            let connection = UnixStream::connect(&path).map_err(|error| error.to_string())?;
            match receive_sockets(connection.as_fd()) {
                Ok((version, sockets)) => {
                    let describe = |socket: &OwnedFd| -> Result<String, String> {
                        let kind = socket_type(socket).map_err(|error| error.to_string())?;
                        let listening =
                            socket_acceptconn(socket).map_err(|error| error.to_string())?;
                        Ok(format!("{kind:?}, listening {listening}"))
                    };
                    Ok(format!(
                        "version {version}: first {}; second {}",
                        describe(&sockets.datagram)?,
                        describe(&sockets.listening)?
                    ))
                }
                Err(error) => Ok(format!("refused: {error}")),
            }
        };
        let bound = ask()?;
        let failed = ask()?;
        Ok(format!(
            "the sockets bound: {bound}\nthe making failed: {failed}\n"
        ))
    });
    let reports = Rc::new(RefCell::new(Vec::new()));
    let reported = Rc::clone(&reports);
    let served = spawn_local(serve(listener, make, move |error| {
        reported.borrow_mut().push(error.to_string());
    }));
    let outcomes = spawn_blocking(move || relay.join())
        .await?
        .map_err(|_| "the relay's thread panicked")??;
    served.abort();
    let reports = reports.borrow().join("\n");
    assert_snapshot!(format!("mode {mode:o}\n{outcomes}reported: {reports}"), @"
    mode 660
    the sockets bound: version 1: first SocketType(2), listening false; second SocketType(1), listening true
    the making failed: refused: pamird closed the connection without the sockets
    reported: the resolver's sockets could not be bound: the netwall is not there
    ");
    Ok(())
}
