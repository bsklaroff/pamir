//! pamird's side of the exchange of the resolver's sockets. The relay
//! connects to `/run/pamir/resolver.sock` when it comes to have an
//! `internet` pod, and pamird binds the two sockets in the netwall's
//! namespace, sends them in one message, and keeps no copy. A failure to
//! bind closes the connection with nothing sent.

use std::{
    fs, io,
    os::{
        fd::AsFd,
        unix::fs::{PermissionsExt, chown},
    },
    path::Path,
    time::Duration,
};

use pamir_netwall::{ResolverSockets, send_sockets};
use pamir_state_files::RELAY_VERSION;
use tokio::{net::UnixListener, time::sleep};
use tracing::warn;

/// Binds the relay's socket for asking at `path`, readable and writable by
/// root and by `group`, the relay's group. It is bound under another name
/// and renamed into place, so the relay never finds it with the wrong
/// owner.
pub fn bind_listener(path: &Path, group: u32) -> io::Result<UnixListener> {
    let mut making = path.as_os_str().to_owned();
    making.push(".new");
    let making = Path::new(&making);
    match fs::remove_file(making) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(making)?;
    fs::set_permissions(making, fs::Permissions::from_mode(0o660))?;
    chown(making, None, Some(group))?;
    fs::rename(making, path)?;
    Ok(listener)
}

/// Serves the exchange: for each connection, makes the sockets with `make` and
/// sends them with [`RELAY_VERSION`], the version of the relay's format. The
/// sockets are sent on the connection as accepted, with no wait for it to be
/// writable, since four bytes and two descriptors never fill a new socket. They
/// are dropped once sent. A failure to make them closes the connection with
/// nothing sent, and is logged. A failure to accept a connection is logged too,
/// and the service goes on. A relay asks again when it does not get its
/// sockets.
pub async fn serve(listener: UnixListener, mut make: impl FnMut() -> io::Result<ResolverSockets>) {
    loop {
        let connection = match listener.accept().await {
            Ok((connection, _)) => connection,
            Err(error) => {
                warn!("the relay's connection could not be accepted: {error}");
                // A full descriptor table stays full until something closes,
                // so the next try waits a moment.
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        match make() {
            Ok(sockets) => {
                if let Err(error) = send_sockets(connection.as_fd(), RELAY_VERSION, &sockets) {
                    warn!("the resolver's sockets could not be sent: {error}");
                }
            }
            Err(error) => warn!("the resolver's sockets could not be bound: {error}"),
        }
    }
}
