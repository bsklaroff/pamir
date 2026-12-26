//! The unix sockets that pamird binds and its services dial. pamird binds
//! each under another name and renames it into place, so the rename tells a
//! service that waits for pamird that pamird listens. [`bind`] and
//! [`hold_one`] are pamird's end, and [`Placed`] and [`Dialer`] a service's.

use std::{
    ffi::OsString,
    fs,
    future::pending,
    io::{self, ErrorKind},
    os::unix::fs::{PermissionsExt, chown},
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use rustix::fs::{Mode, fchmod};
use tokio::{
    net::{UnixListener, UnixSocket, UnixStream},
    select,
    time::{Instant, sleep, sleep_until},
};
use tracing::{error, warn};

use crate::{Also, Backoff, LogLimit, Look, Watch};

/// The connections that wait to be accepted before the kernel refuses more, as
/// tokio's own listener has it.
const BACKLOG: u32 = 1024;

/// The wait before a listener that failed to accept a connection tries again.
/// A full descriptor table stays full until something closes.
const ACCEPT_WAIT: Duration = Duration::from_millis(100);

/// The first wait before a service dials again, after a dial that failed at a
/// socket that is there.
const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait before a service dials again. A connection that lasted
/// longer than this was well, and the waits start again from the first.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Binds a socket at `path`, with `mode`, and with the group `group` where one
/// is given and the service's own where none is. It is bound under another
/// name and renamed into place, so nothing finds it with the wrong owner or
/// mode. What a stopped service left at either name is replaced.
pub fn bind(path: &Path, mode: u32, group: Option<u32>) -> io::Result<UnixListener> {
    let mut making = path.as_os_str().to_owned();
    making.push(".new");
    let making = Path::new(&making);
    match fs::remove_file(making) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = bind_closed(making)?;
    chown(making, None, group)?;
    fs::set_permissions(making, fs::Permissions::from_mode(mode))?;
    fs::rename(making, path)?;
    Ok(listener)
}

/// Binds a socket at `path` that only root may open until its mode is set. The
/// kernel gives the file the mode of the socket, less the umask, so the mode is
/// taken off the socket before it is bound. A socket bound as it comes would be
/// open for a moment to whom the umask lets in, and a connection made then
/// waits to be accepted.
fn bind_closed(path: &Path) -> io::Result<UnixListener> {
    let socket = UnixSocket::new_stream()?;
    fchmod(&socket, Mode::empty())?;
    socket.bind(path)?;
    socket.listen(BACKLOG)
}

/// The next connection to `listener`. A connection that cannot be accepted is
/// logged as `logged` allows, and the next is waited for after a moment. A
/// full descriptor table fails every accept until something closes.
pub async fn accept(listener: &UnixListener, logged: &mut LogLimit<()>) -> UnixStream {
    loop {
        match listener.accept().await {
            Ok((connection, _)) => return connection,
            Err(error) => {
                if let Some(held) = logged.log(()) {
                    warn!(held, "a connection could not be accepted: {error}");
                }
                sleep(ACCEPT_WAIT).await;
            }
        }
    }
}

/// Holds one connection to `listener` at a time, for a service that has one
/// peer: runs what `hold` makes of a connection, and drops it once another
/// comes, since the peer has then given it up. What `hold` makes closes the
/// connection when it is dropped.
pub async fn hold_one<F: Future<Output = ()>>(
    listener: UnixListener,
    mut hold: impl FnMut(UnixStream) -> F,
) {
    let mut held: Option<Pin<Box<F>>> = None;
    let mut logged = LogLimit::new();
    loop {
        let connection = select! {
            connection = accept(&listener, &mut logged) => connection,
            () = async {
                match &mut held {
                    Some(held) => held.await,
                    None => pending().await,
                }
            } => {
                held = None;
                continue;
            }
        };
        // The connection before it is closed first.
        drop(held.take());
        held = Some(Box::pin(hold(connection)));
    }
}

/// A watch for a socket to be moved into place.
pub struct Placed {
    watch: Watch,
    path: PathBuf,
    name: OsString,
}

impl Placed {
    /// Watches for the socket at `path`. The directory that holds it must be
    /// there.
    pub fn new(path: &Path) -> io::Result<Placed> {
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("`{}` names no file in a directory", path.display()),
            ));
        };
        let mut watch = Watch::new()?;
        watch.add(directory, Also::Nothing)?;
        Ok(Placed {
            watch,
            path: path.to_owned(),
            name: name.to_owned(),
        })
    }

    /// Resolves once the name was moved into place since the last call, and at
    /// the first call once there is something at it. It fails where the
    /// directory that holds it goes, since nothing is ever moved into place in
    /// it again. Dropping the future loses nothing.
    pub async fn next(&mut self) -> io::Result<()> {
        loop {
            let mut changed = false;
            for look in self.watch.next().await? {
                match look {
                    Look::All(_) => changed = true,
                    Look::Name(_, name) => changed |= name == self.name,
                    Look::Gone(_) => {
                        return Err(io::Error::new(
                            ErrorKind::NotFound,
                            format!("the directory of `{}` is gone", self.path.display()),
                        ));
                    }
                }
            }
            // A name moved away or removed is a change too.
            if changed && fs::symlink_metadata(&self.path).is_ok() {
                return Ok(());
            }
        }
    }
}

/// The outcome of a dial.
#[derive(Debug)]
pub enum Dialed {
    /// A connection. The service says when it ends, by [`Dialer::ended`].
    Connected(UnixStream),
    /// Nothing listens there: no socket, or one that a stopped service left.
    /// The dialer waits for one to be moved into place.
    Absent,
}

/// The dialing of a socket by a service that keeps one connection to it. It
/// dials at its start, each time the socket is moved into place, since a
/// socket moved is a peer that started, and when the service says that its
/// connection ended. It waits on no timer but after a dial or a connection
/// that fails while the socket stays where it is, for which nothing else says
/// when to dial again.
pub struct Dialer {
    path: PathBuf,
    placed: Placed,
    due: Due,
    /// Whether the connection was made because the one before it ended.
    again: bool,
    connected: Option<Instant>,
    backoff: Backoff,
}

/// When a dialer dials next, unless the socket is moved into place first.
#[derive(Clone, Copy)]
enum Due {
    /// Not before then.
    Moved,
    /// Now.
    Now,
    /// At a time.
    At(Instant),
}

impl Dialer {
    /// A dialer of the socket at `path`. The directory that holds it must be
    /// there.
    pub fn new(path: &Path) -> io::Result<Dialer> {
        Ok(Dialer {
            path: path.to_owned(),
            placed: Placed::new(path)?,
            due: Due::Now,
            again: false,
            connected: None,
            backoff: Backoff::new(FIRST_WAIT, LONGEST_WAIT),
        })
    }

    /// Says that the connection last made has ended. The dialer dials again at
    /// once, and after a wait where that connection was itself made so and
    /// did not last.
    pub fn ended(&mut self) {
        let lasted = self
            .connected
            .take()
            .map_or(Duration::ZERO, |connected| connected.elapsed());
        if !self.again || lasted > LONGEST_WAIT {
            self.again = true;
            self.due = Due::Now;
            self.backoff = Backoff::new(FIRST_WAIT, LONGEST_WAIT);
        } else {
            self.due = Due::At(Instant::now() + self.backoff.failed());
        }
    }

    /// Dials once a dial is due, and says what it came to. It fails only where
    /// the directory that holds the socket goes. A connection given while the
    /// service holds another takes its place. Dropping the future loses
    /// nothing.
    pub async fn next(&mut self) -> io::Result<Dialed> {
        loop {
            let due = self.due;
            select! {
                biased;
                moved = self.placed.next() => {
                    moved?;
                    // The peer started again, whatever came before.
                    self.again = false;
                    self.backoff = Backoff::new(FIRST_WAIT, LONGEST_WAIT);
                }
                () = async {
                    match due {
                        Due::Moved => pending().await,
                        Due::Now => {}
                        Due::At(time) => sleep_until(time).await,
                    }
                } => {}
            }
            self.due = Due::Now;
            let dialed = UnixStream::connect(&self.path).await;
            self.due = Due::Moved;
            match dialed {
                Ok(connection) => {
                    self.connected = Some(Instant::now());
                    return Ok(Dialed::Connected(connection));
                }
                Err(error) => match error.kind() {
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                        return Ok(Dialed::Absent);
                    }
                    ErrorKind::PermissionDenied => {
                        // The next start of the peer may bind it otherwise.
                        error!("`{}` may not be opened: {error}", self.path.display());
                        return Ok(Dialed::Absent);
                    }
                    _ => {
                        let wait = self.backoff.failed();
                        warn!(
                            "`{}` could not be dialed: {error}; dialing again in {} s",
                            self.path.display(),
                            wait.as_secs()
                        );
                        self.due = Due::At(Instant::now() + wait);
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fs::metadata, os::unix::fs::PermissionsExt};

    use tempfile::tempdir;

    use super::bind_closed;

    /// No one but root may open a socket between its bind and the setting of
    /// its mode, whatever the umask. [`super::bind`] leaves no time to look.
    #[tokio::test(flavor = "current_thread")]
    async fn binds_a_socket_with_no_mode() -> Result<(), Box<dyn Error>> {
        let directory = tempdir()?;
        let path = directory.path().join("api.sock.new");
        let _listener = bind_closed(&path)?;
        assert_eq!(metadata(&path)?.permissions().mode() & 0o7777, 0);
        Ok(())
    }
}
