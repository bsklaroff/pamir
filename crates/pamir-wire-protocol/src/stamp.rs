//! The stamp the relay writes at the start of a connection it delivers. The
//! program receiving the connection reads it to learn who is calling.
//!
//! A stamp is a PROXY protocol v2 header, so a stock proxy can read it. Pamir's
//! custom fields carry what the standard's fields cannot. The relay never reads
//! a stamp. Pamir's own programs that receive delivered connections use the
//! reader here. See `docs/reference/internals/wire-protocol.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    net::{Ipv4Addr, SocketAddrV4},
    num::NonZeroU16,
};

use pamir_identifiers::{Hostname, PodName};

use crate::two_bytes;

/// The address and port a stamp carries when there is no real one. A stock
/// proxy closes a connection whose header has no address or a zero address.
/// Loopback is not used, because a reader that trusts loopback would then trust
/// every caller.
pub const PLACEHOLDER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 0, 8), 0);

/// The most bytes a stamp may have.
pub const MAXIMUM_LENGTH: usize = 1024;

/// The number of bytes at a stamp's front that say how many more it has.
pub const PREFIX_LENGTH: usize = 16;

/// The type of the field that holds the calling pod's name.
pub const CALLING_POD: u8 = 0xE1;

/// The type of the field that holds the name the calling pod looked up.
pub const LOOKED_UP_NAME: u8 = 0xE2;

/// The type of the field that marks a connection from a published port. It has
/// no value. Its presence is the message.
pub const PUBLISHED_PORT: u8 = 0xE3;

const SIGNATURE: [u8; 12] = *b"\r\n\r\n\x00\r\nQUIT\n";

/// Version 2 with the PROXY command, then IPv4 over a stream. A stock proxy
/// drops the fields of a header with the LOCAL command.
const VERSION_COMMAND_AND_FAMILY: [u8; 2] = [0x21, 0x11];

/// The bytes of a header's two addresses and two ports.
const ADDRESSES_LENGTH: usize = 12;

/// The caller of a delivered connection, as the relay knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stamp {
    /// A connection a pod's program dialed, delivered to the pod's egress
    /// proxy.
    Outbound {
        pod: PodName,
        address: Ipv4Addr,
        port: NonZeroU16,
        name: Option<Hostname>,
    },
    /// A connection that a published port received.
    PublishedPort {
        /// The peer's address and port. A stamp carries none for a published
        /// port on loopback, and the writer drops one given for it.
        peer: Option<SocketAddrV4>,
        /// The local address and port that accepted the connection. For a port
        /// published on every address, this is the address the caller reached.
        port: SocketAddrV4,
    },
    /// A connection a pod opened through an upstream.
    Upstream { pod: PodName },
}

/// The bytes are not a stamp the relay could have written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StampError;

impl Display for StampError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("the bytes are not a stamp the relay could have written")
    }
}

impl Error for StampError {}

impl Stamp {
    /// Writes the stamp after what `out` holds.
    pub fn write(&self, out: &mut Vec<u8>) {
        let mut fields = Vec::new();
        let (source, destination) = match self {
            Self::Outbound {
                pod,
                address,
                port,
                name,
            } => {
                write_field(&mut fields, CALLING_POD, pod.as_str().as_bytes());
                if let Some(name) = name {
                    write_field(&mut fields, LOOKED_UP_NAME, name.as_str().as_bytes());
                }
                (PLACEHOLDER, SocketAddrV4::new(*address, port.get()))
            }
            Self::PublishedPort { peer, port } => {
                write_field(&mut fields, PUBLISHED_PORT, &[]);
                let source = match peer {
                    Some(peer) if !port.ip().is_loopback() => *peer,
                    Some(_) | None => PLACEHOLDER,
                };
                (source, *port)
            }
            Self::Upstream { pod } => {
                write_field(&mut fields, CALLING_POD, pod.as_str().as_bytes());
                (PLACEHOLDER, PLACEHOLDER)
            }
        };
        out.extend_from_slice(&SIGNATURE);
        out.extend_from_slice(&VERSION_COMMAND_AND_FAMILY);
        out.extend_from_slice(&two_bytes(ADDRESSES_LENGTH + fields.len()));
        out.extend_from_slice(&source.ip().octets());
        out.extend_from_slice(&destination.ip().octets());
        out.extend_from_slice(&source.port().to_be_bytes());
        out.extend_from_slice(&destination.port().to_be_bytes());
        out.extend_from_slice(&fields);
    }

    /// Returns how many bytes of a stamp follow its first [`PREFIX_LENGTH`]. A
    /// reader uses it to take exactly the stamp off a connection.
    pub fn remaining(prefix: [u8; PREFIX_LENGTH]) -> Result<usize, StampError> {
        let [high, low] = prefix
            .strip_prefix(&SIGNATURE)
            .and_then(|rest| rest.strip_prefix(&VERSION_COMMAND_AND_FAMILY))
            .and_then(|length| <[u8; 2]>::try_from(length).ok())
            .ok_or(StampError)?;
        let remaining = usize::from(u16::from_be_bytes([high, low]));
        if (ADDRESSES_LENGTH..=MAXIMUM_LENGTH - PREFIX_LENGTH).contains(&remaining) {
            Ok(remaining)
        } else {
            Err(StampError)
        }
    }

    /// Reads a whole stamp. It skips fields of unknown types, as any stamp
    /// reader should, and takes Pamir's fields in any order. It refuses a stamp
    /// whose addresses and fields are not those of one of the three kinds.
    pub fn read(bytes: &[u8]) -> Result<Self, StampError> {
        let (prefix, rest) = bytes.split_first_chunk().ok_or(StampError)?;
        if Self::remaining(*prefix)? != rest.len() {
            return Err(StampError);
        }
        let (source_address, rest) = rest.split_first_chunk::<4>().ok_or(StampError)?;
        let (destination_address, rest) = rest.split_first_chunk::<4>().ok_or(StampError)?;
        let (source_port, rest) = rest.split_first_chunk::<2>().ok_or(StampError)?;
        let (destination_port, mut fields) = rest.split_first_chunk::<2>().ok_or(StampError)?;
        let source = SocketAddrV4::new(
            Ipv4Addr::from(*source_address),
            u16::from_be_bytes(*source_port),
        );
        let destination = SocketAddrV4::new(
            Ipv4Addr::from(*destination_address),
            u16::from_be_bytes(*destination_port),
        );

        let mut pod = None;
        let mut name = None;
        let mut published_port = None;
        while let Some(([field, high, low], rest)) = fields.split_first_chunk() {
            let (value, rest) = rest
                .split_at_checked(usize::from(u16::from_be_bytes([*high, *low])))
                .ok_or(StampError)?;
            fields = rest;
            let slot = match *field {
                CALLING_POD => &mut pod,
                LOOKED_UP_NAME => &mut name,
                PUBLISHED_PORT => &mut published_port,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(StampError);
            }
        }
        if !fields.is_empty() {
            return Err(StampError);
        }

        let pod = pod
            .map(PodName::try_from)
            .transpose()
            .map_err(|_| StampError)?;
        let name = name
            .map(Hostname::try_from)
            .transpose()
            .map_err(|_| StampError)?;
        match (pod, name, published_port) {
            (None, None, Some([])) if source == PLACEHOLDER => Ok(Self::PublishedPort {
                peer: None,
                port: destination,
            }),
            (None, None, Some([])) if !destination.ip().is_loopback() => Ok(Self::PublishedPort {
                peer: Some(source),
                port: destination,
            }),
            (Some(pod), None, None) if source == PLACEHOLDER && destination == PLACEHOLDER => {
                Ok(Self::Upstream { pod })
            }
            (Some(pod), name, None) if source == PLACEHOLDER => Ok(Self::Outbound {
                pod,
                address: *destination.ip(),
                port: NonZeroU16::new(destination.port()).ok_or(StampError)?,
                name,
            }),
            _ => Err(StampError),
        }
    }
}

fn write_field(out: &mut Vec<u8>, field: u8, value: &[u8]) {
    out.push(field);
    out.extend_from_slice(&two_bytes(value.len()));
    out.extend_from_slice(value);
}
