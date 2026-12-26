//! The resolver's two sockets: bound by pamird on port 53 of the resolver's
//! address inside the netwall's namespace, and handed to the relay over a
//! unix socket, since joining a namespace would take a power that opens
//! anything on the host. The relay asks when it comes to have an `internet`
//! pod. pamird keeps no copy, so while the relay is away nothing holds them.
//!
//! The exchange is one message: the hash of the relay API's schema that pamird
//! has, 32 bytes, and two descriptors, the datagram socket and then the
//! listening one. The relay takes the sockets only from a pamird that it could
//! be told things by, one of the same schema.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use rustix::{
    cmsg_space,
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    },
};

use crate::in_namespace;

/// DNS's port.
const DNS: u16 = 53;

/// The resolver's two sockets.
#[derive(Debug)]
pub struct ResolverSockets {
    /// The datagram socket, for queries over UDP.
    pub datagram: OwnedFd,
    /// The listening socket, for queries over TCP.
    pub listening: OwnedFd,
}

/// Binds the resolver's two sockets on port 53 of `resolver`, inside the
/// network namespace of the descriptor `netwall`.
pub fn bind_resolver(netwall: BorrowedFd<'_>, resolver: Ipv4Addr) -> io::Result<ResolverSockets> {
    in_namespace(netwall, || bind_here(resolver))?
}

/// Binds the two sockets on port 53 of `address`, in the calling thread's
/// network namespace. The standard library sets `SO_REUSEADDR` on the
/// listening socket. A connection the resolver's side closed waits out
/// `TIME_WAIT` on the port, and without that option a binding after the
/// relay drops the pair would be refused for a minute.
fn bind_here(address: Ipv4Addr) -> io::Result<ResolverSockets> {
    let datagram = UdpSocket::bind((address, DNS))?;
    let listening = TcpListener::bind((address, DNS))?;
    Ok(ResolverSockets {
        datagram: datagram.into(),
        listening: listening.into(),
    })
}

/// Sends `sockets` on `connection`, with the hash of the relay API's schema, as
/// one message.
pub fn send_sockets(
    connection: BorrowedFd<'_>,
    schema_hash: &[u8; 32],
    sockets: &ResolverSockets,
) -> io::Result<()> {
    let descriptors = [sockets.datagram.as_fd(), sockets.listening.as_fd()];
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(2))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return Err(io::Error::other("no room for two descriptors"));
    }
    let sent = sendmsg(
        connection,
        &[IoSlice::new(schema_hash)],
        &mut control,
        SendFlags::empty(),
    )?;
    if sent != schema_hash.len() {
        return Err(io::Error::other("the hash was cut short"));
    }
    Ok(())
}

/// Receives the two sockets on `connection`, as the relay does, from a pamird
/// whose relay API has the schema of the hash `schema_hash`.
pub fn receive_sockets(
    connection: BorrowedFd<'_>,
    schema_hash: &[u8; 32],
) -> Result<ResolverSockets, ExchangeError> {
    let mut bytes = [0; 32];
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(2))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = recvmsg(
        connection,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )
    .map_err(|error| ExchangeError::Io(error.to_string()))?;
    let mut descriptors = Vec::new();
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = message {
            descriptors.extend(rights);
        }
    }
    if received.bytes == 0 && descriptors.is_empty() {
        return Err(ExchangeError::Closed);
    }
    // More descriptors than the buffer holds were sent: the kernel closed
    // the rest, and the message is not the exchange's message. Where the
    // buffer holds exactly two, as on a 32-bit machine, the two that arrived
    // would otherwise pass for the exchange's own descriptors.
    if received.flags.contains(ReturnFlags::CTRUNC) {
        return Err(ExchangeError::Descriptors);
    }
    if received.bytes != bytes.len() {
        return Err(ExchangeError::Short);
    }
    let mut descriptors = descriptors.into_iter();
    match (descriptors.next(), descriptors.next(), descriptors.next()) {
        (Some(_), Some(_), None) if bytes != *schema_hash => Err(ExchangeError::Schema),
        (Some(datagram), Some(listening), None) => Ok(ResolverSockets {
            datagram,
            listening,
        }),
        _ => Err(ExchangeError::Descriptors),
    }
}

/// An exchange that did not give the relay its sockets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeError {
    /// The connection failed.
    Io(String),
    /// pamird closed the connection with nothing sent: it could not bind
    /// the sockets.
    Closed,
    /// The hash was cut short.
    Short,
    /// The message held other than two descriptors.
    Descriptors,
    /// pamird's relay API has another schema.
    Schema,
}

impl Display for ExchangeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ExchangeError::Io(error) => write!(formatter, "{error}"),
            ExchangeError::Closed => {
                formatter.write_str("pamird closed the connection without the sockets")
            }
            ExchangeError::Short => formatter.write_str("the hash was cut short"),
            ExchangeError::Descriptors => {
                formatter.write_str("the message did not hold the two sockets")
            }
            ExchangeError::Schema => {
                formatter.write_str("pamird was built with another schema of the relay API")
            }
        }
    }
}

impl Error for ExchangeError {}
