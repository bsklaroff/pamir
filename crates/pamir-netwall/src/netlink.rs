//! The netlink socket: a request answered at once, a dump read to its end,
//! and a listener that takes everything queued. A socket belongs to the
//! network namespace of the thread that opened it, wherever it is used.
//!
//! The kernel does a request's work inside `send` and queues the answer
//! before `send` returns, so a request is two system calls back to back and
//! never waits on pamird's loop. Only a listener is registered with the
//! loop, by its descriptor.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use pamir_netlink_messages::{
    Answer, BuildError, Message, ReadError, Request,
    kernel::{NLM_F_ACK, NLM_F_DUMP_INTR},
    messages,
};
use rustix::{
    io::Errno,
    net::{
        AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, bind,
        netlink::{self, SocketAddrNetlink},
        recvfrom, send, socket_with,
    },
};

/// The most bytes one datagram from the kernel is taken to hold. The kernel
/// sizes a dump's datagram to a page, at most 8 KiB, or to the asker's
/// buffer up to 32 KiB, or larger where a family asks for more. A longer
/// datagram is refused as [`NetlinkError::Truncated`].
const DATAGRAM: usize = 65_536;

/// How many times, the first ask included, a dump is asked for before a
/// change that interrupts each answer makes the dump give up.
const DUMP_ATTEMPTS: usize = 8;

/// The netlink family a socket speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Devices, addresses, routes, and rules (`NETLINK_ROUTE`).
    Route,
    /// nftables and connection tracking (`NETLINK_NETFILTER`).
    Netfilter,
}

/// A netlink socket.
#[derive(Debug)]
pub struct Socket {
    descriptor: OwnedFd,
    sequence: u32,
    /// Whether a dump failed part way. The kernel goes on with a dump only
    /// as its answer is read, and refuses another dump while one runs, so
    /// such a socket asks nothing more.
    unfinished: bool,
}

impl Socket {
    /// Opens a socket of `family`, subscribed to `groups`, in the network
    /// namespace of the calling thread. A socket that asks subscribes to
    /// none, and a socket that listens never asks. [`Socket::ask`],
    /// [`Socket::get`], and [`Socket::dump`] take an answer by its sequence
    /// number alone. An event carries the sequence number of the request
    /// that caused it, whatever process sent the request, so a socket that
    /// both asked and listened could take another process's event for an
    /// answer. A socket subscribed to no group receives its own answers and
    /// nothing else from the kernel.
    pub fn open(family: Family, groups: u32) -> io::Result<Socket> {
        // rustix names `NETLINK_ROUTE`, the default protocol, as none.
        let protocol = match family {
            Family::Route => None,
            Family::Netfilter => Some(netlink::NETFILTER),
        };
        let descriptor = socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            protocol,
        )?;
        bind(&descriptor, &SocketAddrNetlink::new(0, groups))?;
        Ok(Socket::from_descriptor(descriptor))
    }

    /// A socket over a descriptor already open, such as one end of a socket
    /// pair whose other end a test answers as the kernel would.
    pub fn from_descriptor(descriptor: OwnedFd) -> Socket {
        Socket {
            descriptor,
            sequence: 0,
            unfinished: false,
        }
    }

    /// Sends `request` and waits for its acknowledgement. The request asks
    /// for one, whatever its own flags say, so the wait always ends.
    pub fn ask(&mut self, request: &Request) -> Result<(), NetlinkError> {
        let sequence = self.send(request, NLM_F_ACK)?;
        loop {
            for message in self.receive_answers(sequence)? {
                match message.answer()? {
                    Some(Answer::Ack | Answer::Done) => return Ok(()),
                    Some(Answer::Error { errno }) => return Err(kernel(errno)),
                    None => {}
                }
            }
        }
    }

    /// Sends `request`, a request for one object, and returns the message
    /// that answers it.
    pub fn get(&mut self, request: &Request) -> Result<Owned, NetlinkError> {
        let sequence = self.send(request, 0)?;
        loop {
            if let Some(message) = self.receive_answers(sequence)?.into_iter().next() {
                return match message.answer()? {
                    Some(Answer::Error { errno }) => Err(kernel(errno)),
                    Some(Answer::Ack | Answer::Done) => Err(NetlinkError::NoObject),
                    None => Ok(message),
                };
            }
        }
    }

    /// Sends `request`, a dump, and returns every message of its answer. A
    /// dump that a change interrupted is asked for again, since its parts
    /// may disagree. A dump whose answer cannot be read to its end leaves
    /// the socket asking nothing more, and the caller opens another.
    pub fn dump(&mut self, request: &Request) -> Result<Vec<Owned>, NetlinkError> {
        for _ in 0..DUMP_ATTEMPTS {
            let sequence = self.send(request, 0)?;
            let mut found = Vec::new();
            let mut interrupted = false;
            'answer: loop {
                let answers = self.receive_answers(sequence).inspect_err(|_| {
                    self.unfinished = true;
                })?;
                for message in answers {
                    interrupted |= message.flags & NLM_F_DUMP_INTR != 0;
                    match message.answer().inspect_err(|_| self.unfinished = true)? {
                        Some(Answer::Done | Answer::Ack) => break 'answer,
                        Some(Answer::Error { errno }) => return Err(kernel(errno)),
                        None => found.push(message),
                    }
                }
            }
            if !interrupted {
                return Ok(found);
            }
        }
        Err(NetlinkError::Interrupted)
    }

    /// Takes every message queued, without waiting. A loss of events comes
    /// back as [`Received::Lost`], with what was still queued discarded,
    /// since it predates the loss: a message applied after a fresh read
    /// would undo it. A datagram that does not read, or is longer than the
    /// buffer, counts as a loss too, since its messages are gone.
    pub fn receive_queued(&mut self) -> Result<Received, NetlinkError> {
        let mut found = Vec::new();
        loop {
            match self.receive(RecvFlags::DONTWAIT) {
                Ok(datagram) => match owned(&datagram) {
                    Ok(messages) => found.extend(messages),
                    Err(_) => {
                        self.discard();
                        return Ok(Received::Lost);
                    }
                },
                Err(NetlinkError::Io(Errno::AGAIN)) => return Ok(Received::Messages(found)),
                Err(NetlinkError::Io(Errno::NOBUFS) | NetlinkError::Truncated) => {
                    self.discard();
                    return Ok(Received::Lost);
                }
                Err(
                    error @ (NetlinkError::Io(_)
                    | NetlinkError::Read(_)
                    | NetlinkError::Kernel(_)
                    | NetlinkError::Build(_)
                    | NetlinkError::Interrupted
                    | NetlinkError::Unfinished
                    | NetlinkError::NoObject),
                ) => return Err(error),
            }
        }
    }

    /// Discards whatever is queued, until the queue is empty. A loss, a
    /// datagram longer than the buffer, and an interrupted read are
    /// discarded as well, and any other failure ends the discarding.
    fn discard(&mut self) {
        loop {
            match self.receive(RecvFlags::DONTWAIT) {
                Ok(_)
                | Err(NetlinkError::Io(Errno::NOBUFS | Errno::INTR) | NetlinkError::Truncated) => {}
                Err(
                    NetlinkError::Io(_)
                    | NetlinkError::Read(_)
                    | NetlinkError::Kernel(_)
                    | NetlinkError::Build(_)
                    | NetlinkError::Interrupted
                    | NetlinkError::Unfinished
                    | NetlinkError::NoObject,
                ) => return,
            }
        }
    }

    /// Sends `request` under the next sequence number, with `flags` added to
    /// its own, and returns the number.
    fn send(&mut self, request: &Request, flags: u16) -> Result<u32, NetlinkError> {
        if self.unfinished {
            return Err(NetlinkError::Unfinished);
        }
        self.sequence = self.sequence.wrapping_add(1);
        let mut bytes = request.bytes(self.sequence).map_err(NetlinkError::Build)?;
        let own = u16::from_ne_bytes([bytes[6], bytes[7]]);
        bytes[6..8].copy_from_slice(&(own | flags).to_ne_bytes());
        send(&self.descriptor, &bytes, SendFlags::empty()).map_err(NetlinkError::Io)?;
        Ok(self.sequence)
    }

    /// Waits for one datagram, and returns the messages in it that answer
    /// the request numbered `sequence`.
    fn receive_answers(&mut self, sequence: u32) -> Result<Vec<Owned>, NetlinkError> {
        let datagram = self.receive(RecvFlags::empty())?;
        Ok(owned(&datagram)?
            .into_iter()
            .filter(|message| message.sequence == sequence)
            .collect())
    }

    /// Receives one datagram from the kernel. A datagram another process
    /// sent is dropped: a process that shares the namespace could otherwise
    /// forge an answer. One longer than the buffer is refused, not read in
    /// part.
    fn receive(&self, flags: RecvFlags) -> Result<Vec<u8>, NetlinkError> {
        loop {
            let mut datagram = vec![0; DATAGRAM];
            let (_, length, sender) = recvfrom(
                &self.descriptor,
                &mut datagram[..],
                flags | RecvFlags::TRUNC,
            )
            .map_err(NetlinkError::Io)?;
            if length > DATAGRAM {
                return Err(NetlinkError::Truncated);
            }
            let from_another = sender
                .and_then(|sender| SocketAddrNetlink::try_from(sender).ok())
                .is_some_and(|sender| sender.pid() != 0);
            if from_another {
                continue;
            }
            datagram.truncate(length);
            return Ok(datagram);
        }
    }
}

impl AsFd for Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
}

/// The messages of a datagram, each kept as its own bytes.
fn owned(datagram: &[u8]) -> Result<Vec<Owned>, ReadError> {
    messages(datagram)
        .map(|message| {
            message.map(|message| Owned {
                kind: message.kind,
                flags: message.flags,
                sequence: message.sequence,
                body: message.body.to_vec(),
            })
        })
        .collect()
}

/// The kernel's refusal of a request.
fn kernel(errno: u32) -> NetlinkError {
    NetlinkError::Kernel(Errno::from_raw_os_error(
        i32::try_from(errno).unwrap_or(i32::MAX),
    ))
}

/// A message read from the kernel, kept as its own bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owned {
    /// The message's type.
    pub kind: u16,
    /// Its flags.
    pub flags: u16,
    /// The sequence number of the request it answers. An event carries the
    /// number of the request that caused it, or zero.
    pub sequence: u32,
    /// The body after the header.
    pub body: Vec<u8>,
}

impl Owned {
    /// The message, for a reader.
    pub fn message(&self) -> Message<'_> {
        Message {
            kind: self.kind,
            flags: self.flags,
            sequence: self.sequence,
            body: &self.body,
        }
    }

    /// The message's answer to the request it ends.
    fn answer(&self) -> Result<Option<Answer>, ReadError> {
        self.message().answer()
    }
}

/// The messages a listener took from its queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// Every message that was queued, in order.
    Messages(Vec<Owned>),
    /// Events were lost, and what was queued is discarded. The state the
    /// events described is to be read again.
    Lost,
}

/// A request or a dump that did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetlinkError {
    /// A system call on the socket failed.
    Io(Errno),
    /// The kernel's answer does not read.
    Read(ReadError),
    /// The kernel refused the request, or cut a dump short.
    Kernel(Errno),
    /// A datagram was longer than the buffer.
    Truncated,
    /// A request could not be built.
    Build(BuildError),
    /// Every attempt at a dump was interrupted by a change.
    Interrupted,
    /// A dump failed part way on the socket, and the socket asks nothing
    /// more.
    Unfinished,
    /// A request answered with no object, where one was asked for.
    NoObject,
}

impl Display for NetlinkError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            NetlinkError::Io(errno) => write!(formatter, "the netlink socket: {errno}"),
            NetlinkError::Read(error) => write!(formatter, "{error}"),
            NetlinkError::Kernel(errno) => write!(formatter, "the kernel refused: {errno}"),
            NetlinkError::Truncated => {
                formatter.write_str("the kernel's answer was longer than the buffer")
            }
            NetlinkError::Build(error) => write!(formatter, "a request: {error}"),
            NetlinkError::Interrupted => formatter
                .write_str("every attempt at a dump was interrupted by a change to what it lists"),
            NetlinkError::Unfinished => formatter.write_str(
                "a dump failed part way on the netlink socket, so the socket asks nothing more",
            ),
            NetlinkError::NoObject => {
                formatter.write_str("the kernel answered with no object where one was asked for")
            }
        }
    }
}

impl Error for NetlinkError {}

impl From<ReadError> for NetlinkError {
    fn from(error: ReadError) -> NetlinkError {
        NetlinkError::Read(error)
    }
}

impl From<io::Error> for NetlinkError {
    fn from(error: io::Error) -> NetlinkError {
        NetlinkError::Io(Errno::from_io_error(&error).unwrap_or(Errno::IO))
    }
}
