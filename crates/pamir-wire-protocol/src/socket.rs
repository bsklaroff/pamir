//! Frames read off a socket and written to one, and the waits netshim or the
//! relay makes on a socket.
//!
//! A call is always tried before netshim or the relay waits, and a wait forgets
//! what tokio remembers of a socket's readiness first, so it ends only on
//! something new. Nothing here trusts a remembered readiness past one call: an
//! event may come with nothing new behind it.
//!
//! Each call here first spends one unit of tokio's budget for the task, as
//! tokio's own sockets do. A call that succeeds never waits, so a loop of
//! calls that keep succeeding would otherwise hold the one thread. Once the
//! budget is spent, the task lets other tasks run, and goes on at its next
//! turn. The budget is spent only before a call. Nothing awaits between a
//! call that would block and its wait, since the wait would forget an event
//! that came in between. See `docs/reference/internals/wire-protocol.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    future::Future,
    io,
    os::fd::AsFd,
    time::Duration,
};

use rustix::{
    io::{Errno, read},
    net::{SendFlags, send},
};
use tokio::{
    io::{Interest, Ready},
    net::{TcpStream, UnixStream},
    task::coop::consume_budget,
    time::{Instant, timeout_at},
};

use crate::frame::{HEADER_LENGTH, Header, HeaderError, MAXIMUM_LENGTH};

/// How long a connection's frame has to arrive. A connection that has sent
/// none by then holds descriptors for nothing.
pub const FRAME_DEADLINE: Duration = Duration::from_secs(15);

/// A stream socket whose readiness the loop can tell: tokio's unix and TCP
/// streams.
pub trait Stream: AsFd {
    /// Waits for the socket to be ready for `interest`.
    fn ready(&self, interest: Interest) -> impl Future<Output = io::Result<Ready>>;

    /// Forgets what the loop remembers of the socket's readiness for
    /// `interest`.
    fn forget(&self, interest: Interest);

    /// Whether the peer may send urgent data, as a TCP peer may with
    /// `MSG_OOB`.
    fn may_hold_urgent_data(&self) -> bool;
}

impl Stream for UnixStream {
    fn ready(&self, interest: Interest) -> impl Future<Output = io::Result<Ready>> {
        UnixStream::ready(self, interest)
    }

    fn forget(&self, interest: Interest) {
        let _cleared: io::Result<()> =
            self.try_io(interest, || Err(io::ErrorKind::WouldBlock.into()));
    }

    fn may_hold_urgent_data(&self) -> bool {
        false
    }
}

impl Stream for TcpStream {
    fn ready(&self, interest: Interest) -> impl Future<Output = io::Result<Ready>> {
        TcpStream::ready(self, interest)
    }

    fn forget(&self, interest: Interest) {
        let _cleared: io::Result<()> =
            self.try_io(interest, || Err(io::ErrorKind::WouldBlock.into()));
    }

    fn may_hold_urgent_data(&self) -> bool {
        true
    }
}

/// Waits for something new on `stream`: the readiness the loop remembers is
/// forgotten first, since the call that was just tried says more than it.
pub async fn wait(stream: &impl Stream, interest: Interest) -> io::Result<Ready> {
    stream.forget(interest);
    stream.ready(interest).await
}

/// A frame's fields, as many bytes as its header said.
#[derive(Clone, Copy, Debug)]
pub struct FrameFields {
    bytes: [u8; MAXIMUM_LENGTH - HEADER_LENGTH],
    length: usize,
}

impl FrameFields {
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or_default()
    }
}

/// An error reading a frame off a socket.
#[derive(Debug)]
pub enum ReadFrameError {
    /// The frame did not arrive by its deadline.
    TimedOut,
    /// The socket ended before the frame did.
    Ended,
    /// The header did not read. The reader no longer knows where the next
    /// frame begins.
    Header(HeaderError),
    Io(io::Error),
}

impl Display for ReadFrameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("no frame came in time"),
            Self::Ended => formatter.write_str("the connection ended within a frame"),
            Self::Header(error) => Display::fmt(error, formatter),
            Self::Io(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for ReadFrameError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TimedOut | Self::Ended => None,
            Self::Header(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

/// Reads one frame off `stream`, and no byte past it, since a stamp or a
/// program's own bytes may follow at once. `header` is the reader of the group
/// of frames expected, such as `RelayOpen::header`. The caller reads the fields
/// with the header's own `fields`.
///
/// A frame that opens a connection has a `deadline`. A message on the control
/// connection has none, since the relay may send nothing for a long time.
pub async fn read_frame<Kind: Copy>(
    stream: &impl Stream,
    header: fn([u8; HEADER_LENGTH]) -> Result<Header<Kind>, HeaderError>,
    deadline: Option<Instant>,
) -> Result<(Header<Kind>, FrameFields), ReadFrameError> {
    let read = async {
        let mut header_bytes = [0; HEADER_LENGTH];
        read_exactly(stream, &mut header_bytes).await?;
        let header = header(header_bytes).map_err(ReadFrameError::Header)?;
        let mut fields = FrameFields {
            bytes: [0; MAXIMUM_LENGTH - HEADER_LENGTH],
            length: header.length(),
        };
        let wanted = fields
            .bytes
            .get_mut(..header.length())
            .ok_or(ReadFrameError::Ended)?;
        read_exactly(stream, wanted).await?;
        Ok((header, fields))
    };
    match deadline {
        Some(deadline) => timeout_at(deadline, read)
            .await
            .unwrap_or(Err(ReadFrameError::TimedOut)),
        None => read.await,
    }
}

/// Fills `buffer` from `stream`, waiting as it needs to. It fails with
/// [`ReadFrameError::Ended`] where the stream ends first, and never with
/// [`ReadFrameError::TimedOut`] or [`ReadFrameError::Header`].
pub async fn read_exactly(stream: &impl Stream, buffer: &mut [u8]) -> Result<(), ReadFrameError> {
    let mut filled = 0;
    while let Some(rest) = buffer.get_mut(filled..)
        && !rest.is_empty()
    {
        consume_budget().await;
        match read(stream, rest) {
            Ok(0) => return Err(ReadFrameError::Ended),
            Ok(count) => filled += count,
            Err(error) if error == Errno::AGAIN => {
                wait(stream, Interest::READABLE)
                    .await
                    .map_err(ReadFrameError::Io)?;
            }
            Err(error) if error == Errno::INTR => {}
            Err(error) => return Err(ReadFrameError::Io(error.into())),
        }
    }
    Ok(())
}

/// Writes all of `bytes` to `stream`, such as a frame before what it opens is
/// carried, waiting as it needs to.
pub async fn write_all(stream: &impl Stream, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while let Some(rest) = bytes.get(written..)
        && !rest.is_empty()
    {
        consume_budget().await;
        match send(stream, rest, SendFlags::NOSIGNAL) {
            Ok(count) => written += count,
            Err(error) if error == Errno::AGAIN => {
                wait(stream, Interest::WRITABLE).await?;
            }
            Err(error) if error == Errno::INTR => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Waits for `stream`'s peer to hang up. The stream may still hold bytes
/// unread. A notice that it has more does not end the wait, and only the
/// kernel's notice of the hang-up does.
pub async fn hung_up(stream: &impl Stream) {
    loop {
        match wait(stream, Interest::READABLE).await {
            Ok(ready) if !ready.is_read_closed() => {}
            Ok(_) | Err(_) => return,
        }
    }
}

/// Writes what of `bytes` the socket takes now, and returns how many it took.
/// It never waits for the socket. A write interrupted by a signal is made
/// again.
pub async fn write_now(stream: &impl Stream, bytes: &[u8]) -> io::Result<usize> {
    consume_budget().await;
    loop {
        match send(stream, bytes, SendFlags::NOSIGNAL) {
            Ok(count) => return Ok(count),
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => return Ok(0),
            Err(error) => return Err(error.into()),
        }
    }
}
