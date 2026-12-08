//! `ingress.sock`, where the relay connects for each connection it delivers
//! into the pod and for the control connection. Each connection opens with a
//! frame netshim reads within [`FRAME_DEADLINE`]. A delivery is carried to its
//! listener, and a delivery netshim cannot place is closed.
//!
//! netshim moves a fresh socket into place over `ingress.sock` when
//! [`Asking`] says. The move is the relay's cue to dial.

use std::{
    fs::{self, Permissions},
    io, mem,
    net::Ipv4Addr,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream},
    },
    path::Path,
    rc::Rc,
};

use pamir_identifiers::{RelaySocket, SocketName};
use pamir_wire_protocol::{
    carry::Connection,
    definitions::ListenerForm,
    frame::RelayOpen,
    socket::{FRAME_DEADLINE, ReadFrameError, read_frame, wait},
};
use rustix::{
    io::Errno,
    net::{SocketFlags, accept_with},
};
use tokio::{
    io::Interest,
    net::{TcpStream, UnixListener, UnixStream},
    select,
    task::{AbortHandle, spawn_local},
    time::{Instant, sleep_until},
};

use crate::{
    Asking, Backoff, Ended, ServeError, Shared, after_failed_accept, control, files, say::Fault,
};

/// The state that decides when netshim moves `ingress.sock` into place.
#[derive(Debug, Default)]
pub(crate) struct State {
    asking: Asking,
    /// The connections taken whose frame is not yet read or given up.
    unsettled: usize,
    /// The control connection netshim holds.
    control: Option<AbortHandle>,
    /// The waits between moves that fail. A control connection that arrives
    /// starts them again, since no move is wanted until it ends.
    backoff: Backoff,
    /// The earliest time of the next try, after a move that failed. A look
    /// before then tries nothing, whatever brought it. A control connection
    /// that arrives clears it with the waits.
    not_before: Option<Instant>,
}

/// The listening socket at `ingress.sock`.
#[derive(Debug)]
pub(crate) struct Ingress {
    listener: UnixListener,
}

impl Ingress {
    /// Binds `ingress.sock` in `netshim_directory`. Its group may connect:
    /// the directory's default access list lets the relay in, and a file's
    /// group bits mask that list.
    ///
    /// The socket is bound under [`files::OTHER_NAME`], given its mode, made
    /// ready for the loop, and renamed into place last. So the relay never
    /// sees a file that netshim cannot yet serve. No program of the pod may
    /// write the netshim directory. The standard library's bind listens with
    /// the longest queue the kernel allows.
    pub(crate) fn start(netshim_directory: &Path) -> io::Result<Ingress> {
        let other = netshim_directory.join(files::OTHER_NAME);
        match fs::remove_file(&other) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = StdUnixListener::bind(&other)?;
        fs::set_permissions(&other, Permissions::from_mode(0o660))?;
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        fs::rename(&other, netshim_directory.join(RelaySocket::Ingress.file()))?;
        Ok(Ingress { listener })
    }

    /// Takes each connection as it comes, and moves a fresh socket into place
    /// whenever the rule says. A move that fails is tried again, after 100 ms
    /// at first and at most 10 s apart, while the rule still asks for it.
    /// Returns once the socket has failed for good.
    pub(crate) async fn serve(mut self, shared: &Rc<Shared>) -> ServeError {
        let mut short = Backoff::default();
        loop {
            let not_before = shared.ingress.borrow().not_before;
            // A connection waiting is taken before anything else, so netshim
            // looks at the rule only once none is waiting.
            let accepted = select! {
                biased;
                accepted = self.listener.accept() => Some(accepted),
                () = shared.reconsider.notified() => None,
                () = sleep_until(not_before.unwrap_or_else(Instant::now)), if not_before.is_some() => None,
            };
            match accepted {
                Some(Ok((stream, _))) => {
                    short.succeeded();
                    take(shared, stream);
                }
                Some(Err(error)) => {
                    if let Err(error) = after_failed_accept(error, &mut short).await {
                        return ServeError::Ingress(error);
                    }
                }
                None => {
                    let now = Instant::now();
                    let due = {
                        let mut state = shared.ingress.borrow_mut();
                        if state.not_before.is_some_and(|time| time <= now) {
                            state.not_before = None;
                        }
                        state.not_before.is_none()
                    };
                    if due {
                        match self.move_if_asked(shared) {
                            Look::Nothing => {}
                            Look::Moved => shared.ingress.borrow_mut().backoff.succeeded(),
                            Look::Failed => {
                                let mut state = shared.ingress.borrow_mut();
                                let wait = state.backoff.failed();
                                state.not_before = Some(now + wait);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Moves a fresh socket into place where the rule says, and takes what
    /// is still waiting on the old one before closing it.
    ///
    /// tokio tries no `accept` until its record of the socket's readiness
    /// says there is something to take, and that record can lag the kernel's
    /// queue. So netshim first asks the kernel itself, and a connection
    /// waiting there is taken in place of the move.
    fn move_if_asked(&mut self, shared: &Rc<Shared>) -> Look {
        let moves = {
            let state = shared.ingress.borrow();
            state
                .asking
                .moves(state.control.is_some(), state.unsettled == 0)
        };
        if !moves {
            return Look::Nothing;
        }
        match accept_with(&self.listener, SocketFlags::NONBLOCK | SocketFlags::CLOEXEC) {
            // A connection taken settles later, and that brings the next look.
            // A connection the loop cannot register is closed, and the move
            // is tried again, since nothing else would bring a look.
            Ok(socket) => {
                return if take_registered(shared, StdUnixStream::from(socket)) {
                    Look::Nothing
                } else {
                    Look::Failed
                };
            }
            Err(Errno::AGAIN) => {}
            Err(_) => return Look::Failed,
        }
        let fresh = match Ingress::start(&shared.netshim_directory) {
            Ok(fresh) => fresh,
            Err(error) => {
                shared.faults.first(
                    Fault::Move,
                    format_args!(
                        "netshim could not move {} into place: {error}",
                        RelaySocket::Ingress.file()
                    ),
                );
                return Look::Failed;
            }
        };
        let old = mem::replace(self, fresh).listener;
        // A failure of one connection is passed over. A connection that
        // cannot be taken from the old socket otherwise is closed with it.
        loop {
            match accept_with(&old, SocketFlags::NONBLOCK | SocketFlags::CLOEXEC) {
                Ok(socket) => {
                    take_registered(shared, StdUnixStream::from(socket));
                }
                Err(Errno::INTR | Errno::CONNABORTED) => {}
                Err(_) => break,
            }
        }
        // The move is marked after the old socket is emptied. A connection
        // that waited there came before the move, and asks for no other.
        shared.ingress.borrow_mut().asking.moving();
        Look::Moved
    }
}

/// The outcome of a look at the rule for moving `ingress.sock`.
#[derive(Clone, Copy, Debug)]
enum Look {
    /// No move now: the rule asks for none, or a connection was taken in
    /// place of the move.
    Nothing,
    Moved,
    /// The move failed, and is tried again.
    Failed,
}

/// Takes a connection that is not yet registered with the loop, and returns
/// whether it could be. One the loop cannot register is closed.
fn take_registered(shared: &Rc<Shared>, stream: StdUnixStream) -> bool {
    match UnixStream::from_std(stream) {
        Ok(stream) => {
            take(shared, stream);
            true
        }
        Err(_) => false,
    }
}

/// Takes a connection, and reads its frame in a task of its own.
fn take(shared: &Rc<Shared>, stream: UnixStream) {
    {
        let mut state = shared.ingress.borrow_mut();
        state.unsettled += 1;
        if state.control.is_none() {
            state.asking.taken_without_control();
        }
    }
    spawn_local(opened(Rc::clone(shared), stream));
}

/// Reads a connection's frame, and serves what it opens.
async fn opened(shared: Rc<Shared>, stream: UnixStream) {
    let read = read_frame(
        &stream,
        RelayOpen::header,
        Some(Instant::now() + FRAME_DEADLINE),
    )
    .await;
    let opened = match read {
        Ok((header, fields)) => header.fields(fields.as_slice()).map_err(|error| {
            shared.faults.first(
                Fault::Frame,
                format_args!("netshim closed a connection whose frame does not read: {error}"),
            );
        }),
        Err(ReadFrameError::Header(error)) => {
            shared.faults.first(
                Fault::Frame,
                format_args!("netshim closed a connection whose frame does not read: {error}"),
            );
            Err(())
        }
        Err(ReadFrameError::TimedOut | ReadFrameError::Ended | ReadFrameError::Io(_)) => Err(()),
    };
    match opened {
        Ok(RelayOpen::Control) => {
            begin_control(&shared, stream);
            settled(&shared);
        }
        Ok(RelayOpen::Listener { listener }) => {
            settled(&shared);
            deliver(&shared, &listener, stream).await;
        }
        Err(()) => settled(&shared),
    }
}

/// Counts a connection's frame as read or given up.
fn settled(shared: &Shared) {
    let mut state = shared.ingress.borrow_mut();
    state.unsettled = state.unsettled.saturating_sub(1);
    shared.reconsider.notify_one();
}

/// Takes `stream` as the control connection in place of any older one, and
/// closes the older one.
fn begin_control(shared: &Rc<Shared>, stream: UnixStream) {
    let mut state = shared.ingress.borrow_mut();
    state.backoff.succeeded();
    state.not_before = None;
    let asked = state.asking.arrived();
    let task = spawn_local(control::run(Rc::clone(shared), stream, asked));
    if let Some(older) = state.control.replace(task.abort_handle()) {
        older.abort();
    }
}

/// Records how the control connection netshim holds ended. A connection that
/// a newer one replaced never gets here: its task was aborted, and an aborted
/// task is never polled again.
pub(crate) fn control_ended(shared: &Shared, ended: Ended, asked: bool) {
    let mut state = shared.ingress.borrow_mut();
    state.control = None;
    state.asking.ended(ended, asked);
    shared.reconsider.notify_one();
}

/// Carries a delivery to its listener. A dial to a path listener whose queue
/// is full fails at once, under the kernel as under gVisor. A dial to a port
/// listener whose queue is full waits, and netshim drops it if the relay's
/// end closes whole meanwhile. An end closed for writing alone still waits
/// for a reply.
async fn deliver(shared: &Shared, listener: &SocketName, relay: UnixStream) {
    let Some(form) = shared.form(listener) else {
        return;
    };
    match form {
        ListenerForm::Path => {
            let path = shared.files.join(files::socket_file(listener.as_str()));
            let dialed = select! {
                dialed = UnixStream::connect(path) => dialed,
                () = gone(&relay) => return,
            };
            if let Ok(inner) = dialed {
                Connection::new(relay, inner)
                    .carry(shared.pool.clone())
                    .await;
            }
        }
        ListenerForm::Port(port) => {
            let dialed = select! {
                dialed = TcpStream::connect((Ipv4Addr::LOCALHOST, port.get())) => dialed,
                () = gone(&relay) => return,
            };
            if let Ok(inner) = dialed {
                let _unset = inner.set_nodelay(true);
                Connection::new(relay, inner)
                    .carry(shared.pool.clone())
                    .await;
            }
        }
    }
}

/// Waits for the peer of `relay` to close its end whole. A unix socket's peer
/// that closes whole hangs it up both ways, where one that shuts its writing
/// leaves it writable. A notice of something else does not end the wait.
async fn gone(relay: &UnixStream) {
    loop {
        match wait(relay, Interest::WRITABLE).await {
            Ok(ready) if !ready.is_write_closed() => {}
            Ok(_) | Err(_) => return,
        }
    }
}
