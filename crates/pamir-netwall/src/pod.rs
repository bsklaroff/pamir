//! The netwall's side of an `internet` pod's start and end: its veth, both
//! of its ends' addresses, the pod's default route, and at its end the
//! deletion of its address's connection records. The pod runner owns the rest
//! of the pod, and hands over a descriptor of the pod's network namespace.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, BorrowedFd},
};

use pamir_identifiers::{Namespace, PodName};
use pamir_netlink_messages::{
    Message, ReadError,
    conntrack::{Record, delete_record, list_records},
    route::{Link, NewRoute, delete_link, get_link, new_address, new_route, new_veth, set_up},
};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use crate::{Family, NetlinkError, Owned, Pair, Socket, in_namespace};

/// The name of a pod's end of its veth, inside the pod.
const POD_DEVICE: &str = "eth0";

/// The name of a pod's veth on the netwall's side: `pmr` and twelve hex digits
/// of a SHA-256 of its namespace's name and its own, joined by `/`. No name
/// holds a `/`, so no two pairs of names give one hash's input. It fits Linux's
/// 15 characters. [`start_pod`] and [`end_pod`] find the veth by it, and
/// install counts the pods' veths by its pattern.
pub fn veth_name(namespace: &Namespace, pod: &PodName) -> String {
    let mut hasher = Sha256::new();
    hasher.update(namespace.as_str().as_bytes());
    hasher.update(b"/");
    hasher.update(pod.as_str().as_bytes());
    let digest = hasher.finalize();
    let mut name = String::from("pmr");
    for byte in &digest[..6] {
        name.push_str(&format!("{byte:02x}"));
    }
    name
}

/// Makes a pod's veth, its end `name` in the netwall and `eth0` in the pod,
/// gives both ends their addresses and sets them up, and gives the pod its
/// default route. A veth of the same name left by an earlier start under
/// the pod's name is removed, and the making tried once more. The kernel
/// readies a new veth's queue a moment after the veth is set up, up to a
/// second later, and drops what the veth is given before then. This
/// function returns without waiting for that, so a pod's first packets may
/// be lost.
pub fn start_pod(
    netwall: BorrowedFd<'_>,
    pod: BorrowedFd<'_>,
    name: &str,
    pair: Pair,
) -> Result<(), PodError> {
    let descriptor = u32::try_from(pod.as_raw_fd()).map_err(|_| PodError::Join(Errno::BADF))?;
    in_namespace(netwall, || -> Result<(), PodError> {
        let mut socket = open()?;
        match socket.ask(&new_veth(name, POD_DEVICE, descriptor)) {
            Err(NetlinkError::Kernel(Errno::EXIST)) => {
                // The kernel answers so for a name taken in either
                // namespace. With no veth of `name` here, it is `eth0`
                // that the pod's namespace already holds.
                let stale = match socket.get(&get_link(name)) {
                    Ok(stale) => Link::read(&stale.message())?.ok_or(NetlinkError::NoObject)?,
                    Err(NetlinkError::Kernel(Errno::NODEV)) => {
                        return Err(PodError::Device(POD_DEVICE));
                    }
                    Err(error) => return Err(error.into()),
                };
                socket.ask(&delete_link(stale.index))?;
                // With the stale veth gone, the name taken can only be the
                // pod's own `eth0`.
                match socket.ask(&new_veth(name, POD_DEVICE, descriptor)) {
                    Ok(()) => {}
                    Err(NetlinkError::Kernel(Errno::EXIST)) => {
                        return Err(PodError::Device(POD_DEVICE));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        let near =
            Link::read(&socket.get(&get_link(name))?.message())?.ok_or(NetlinkError::NoObject)?;
        socket.ask(&new_address(near.index, pair.netwall, 31, None))?;
        Ok(socket.ask(&set_up(near.index))?)
    })
    .map_err(|error| PodError::joining(&error))??;
    in_namespace(pod, || -> Result<(), PodError> {
        let mut socket = open()?;
        let far = Link::read(&socket.get(&get_link(POD_DEVICE))?.message())?
            .ok_or(NetlinkError::NoObject)?;
        socket.ask(&new_address(far.index, pair.pod, 31, None))?;
        socket.ask(&set_up(far.index))?;
        socket.ask(&new_route(&NewRoute {
            destination: Ipv4Addr::UNSPECIFIED,
            length: 0,
            gateway: pair.netwall,
            device: far.index,
            source: Some(pair.pod),
        }))?;
        Ok(())
    })
    .map_err(|error| PodError::joining(&error))?
}

/// Ends a pod's network: removes its veth, and with it the pod's end, and then
/// deletes the connection records of its address in the netwall's namespace and
/// in the host's namespace. The host's namespace is the calling thread's
/// namespace. Records deleted while the veth stands come back as the pod's
/// packets still arrive, and none come back once it is gone. Returns how many
/// records were deleted.
pub fn end_pod(netwall: BorrowedFd<'_>, name: &str, address: Ipv4Addr) -> Result<usize, PodError> {
    let in_netwall = in_namespace(netwall, || -> Result<usize, NetlinkError> {
        let mut socket = open()?;
        match socket.get(&get_link(name)) {
            Ok(link) => {
                let link = Link::read(&link.message())?.ok_or(NetlinkError::NoObject)?;
                match socket.ask(&delete_link(link.index)) {
                    Ok(()) | Err(NetlinkError::Kernel(Errno::NODEV)) => {}
                    Err(error) => return Err(error),
                }
            }
            Err(NetlinkError::Kernel(Errno::NODEV)) => {}
            Err(error) => return Err(error),
        }
        delete_records(address)
    })
    .map_err(|error| PodError::joining(&error))??;
    Ok(in_netwall + delete_records(address)?)
}

/// Deletes every connection record whose original source is `address`, in
/// the calling thread's network namespace, and returns how many it deleted.
/// A record gone meanwhile is no error.
pub fn delete_records(address: Ipv4Addr) -> Result<usize, NetlinkError> {
    let mut socket = Socket::open(Family::Netfilter, 0).map_err(NetlinkError::from)?;
    let listing = socket.dump(&list_records(address))?;
    let mut deleted = 0;
    for record in records_of(address, listing.iter().map(Owned::message))? {
        match socket.ask(&delete_record(&record)) {
            Ok(()) => deleted += 1,
            Err(NetlinkError::Kernel(Errno::NOENT)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(deleted)
}

/// The records among `messages` whose original source is `address`. The
/// kernel filters a listing by its source, and the source is checked here
/// as well, since a kernel that ignored the filter would list every record.
pub fn records_of<'a>(
    address: Ipv4Addr,
    messages: impl IntoIterator<Item = Message<'a>>,
) -> Result<Vec<Record>, ReadError> {
    let mut found = Vec::new();
    for message in messages {
        if let Some(record) = Record::read(&message)?
            && record.summary()?.source == Some(address)
        {
            found.push(record);
        }
    }
    Ok(found)
}

/// A route family socket that asks.
fn open() -> Result<Socket, NetlinkError> {
    Socket::open(Family::Route, 0).map_err(NetlinkError::from)
}

/// A pod's start or end that did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PodError {
    /// A request on a netlink socket failed.
    Netlink(NetlinkError),
    /// The thread could not step into a network namespace.
    Join(Errno),
    /// A device of this name is already in the pod's namespace.
    Device(&'static str),
}

impl PodError {
    /// The error of a failed join of a network namespace.
    fn joining(error: &io::Error) -> PodError {
        PodError::Join(Errno::from_io_error(error).unwrap_or(Errno::IO))
    }
}

impl Display for PodError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            PodError::Netlink(error) => write!(formatter, "{error}"),
            PodError::Join(errno) => {
                write!(
                    formatter,
                    "the thread could not step into the network namespace: {errno}"
                )
            }
            PodError::Device(name) => {
                write!(
                    formatter,
                    "the pod's network namespace already holds {name}"
                )
            }
        }
    }
}

impl Error for PodError {}

impl From<NetlinkError> for PodError {
    fn from(error: NetlinkError) -> PodError {
        PodError::Netlink(error)
    }
}

impl From<ReadError> for PodError {
    fn from(error: ReadError) -> PodError {
        PodError::Netlink(error.into())
    }
}
