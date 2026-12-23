//! The netwall's network namespace: made once in a boot, pinned at
//! `/run/pamir/netwall` so that it outlives pamird, and found again at every
//! later start. The module also holds the way pamird's one thread steps into
//! another network namespace and back, with no `await` between, since a
//! socket or a child belongs to the namespace of the thread that made it.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    fs::{self, File},
    io::{self, ErrorKind},
    net::Ipv4Addr,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::{Path, PathBuf},
    process,
};

use pamir_netlink_messages::{
    ReadError,
    kernel::RTM_NEWADDR,
    route::{Address, Link, delete_address, dump_addresses, get_link, new_address, set_up},
};
use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
    mount::mount_bind,
    thread::{LinkNameSpaceType, UnshareFlags, move_into_link_name_space, unshare_unsafe},
};

use crate::{Family, HostAddress, NetlinkError, Prefix, Range, Socket, host_address};

/// Where the netwall's namespace is pinned.
pub const NETWALL_PIN: &str = "/run/pamir/netwall";

/// The calling thread's own network namespace, as the kernel shows it.
const THREAD_NAMESPACE: &str = "/proc/thread-self/ns/net";

/// Runs `work` inside the network namespace of the descriptor `namespace`,
/// and returns the calling thread to its own. A thread that cannot return
/// would act in the wrong namespace from then on, so the process aborts. For
/// pamird, systemd then starts it again.
pub fn in_namespace<T>(namespace: BorrowedFd<'_>, work: impl FnOnce() -> T) -> io::Result<T> {
    // The thread is sent home only once it has left, so a join that fails
    // returns its error.
    let home = File::open(THREAD_NAMESPACE)?;
    move_into_link_name_space(namespace, Some(LinkNameSpaceType::Network))?;
    let home = Home(home);
    let result = work();
    drop(home);
    Ok(result)
}

/// The calling thread's own namespace. The thread returns to it when this
/// drops: after its work, and while a panic unwinds out of it too.
struct Home(File);

impl Drop for Home {
    fn drop(&mut self) {
        return_home(self.0.as_fd());
    }
}

/// Returns the calling thread to `home`, or ends the process.
fn return_home(home: BorrowedFd<'_>) {
    if move_into_link_name_space(home, Some(LinkNameSpaceType::Network)).is_err() {
        process::abort();
    }
}

/// A change that the netwall's loopback needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopbackChange {
    /// Sets loopback up.
    SetUp,
    /// Adds the resolver's address, as a `/32`.
    AddResolver(Ipv4Addr),
    /// Removes an address that is neither the resolver's address nor one of
    /// loopback's own addresses, such as the resolver's address of a range
    /// no longer in force, or an address with a peer.
    Remove(HostAddress),
}

/// The changes that bring loopback to what the netwall needs: up, holding
/// the resolver's address, and holding no other address outside
/// `127.0.0.0/8`.
pub fn loopback_changes(
    up: bool,
    addresses: &[HostAddress],
    resolver: Ipv4Addr,
) -> Vec<LoopbackChange> {
    let loopback = Prefix::containing(Ipv4Addr::LOCALHOST, 8);
    let resolvers = |held: &HostAddress| {
        held.local == resolver && held.address == resolver && held.length == 32
    };
    let mut changes = Vec::new();
    if !up {
        changes.push(LoopbackChange::SetUp);
    }
    for held in addresses {
        let own = loopback.contains_address(held.local) && loopback.contains_address(held.address);
        if !resolvers(held) && !own {
            changes.push(LoopbackChange::Remove(*held));
        }
    }
    if !addresses.iter().any(resolvers) {
        changes.push(LoopbackChange::AddResolver(resolver));
    }
    changes
}

/// Makes the netwall's namespace and pins it at `pin`, or finds the one
/// pinned there and corrects its loopback, and returns a descriptor of it.
/// The pin is the last step of the making, so every namespace pinned has a
/// correct loopback, and a start that fails before the pin leaves none.
///
/// A missing pin is the first start after a boot. A pin that is no network
/// namespace is the empty file a start leaves when it fails between making
/// the file and binding onto it, and the next start finishes the making. The
/// kernel decides whether a file is a network namespace: it refuses a join
/// of anything else with `EINVAL`.
pub fn make_or_find(pin: &Path, range: Range) -> Result<OwnedFd, NamespaceError> {
    // A FIFO at the pin, opened without blocking, cannot hang the start, and
    // a terminal there does not become pamird's.
    let namespace = match open(
        pin,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => opened,
        Err(Errno::NOENT) => return make(pin, range),
        Err(error) => return Err(at("opening the pin", pin)(error.into())),
    };
    match in_namespace(namespace.as_fd(), || correct_loopback(range.resolver())) {
        Ok(corrected) => {
            corrected?;
            Ok(namespace)
        }
        Err(error) if error.kind() == ErrorKind::InvalidInput => {
            drop(namespace);
            make(pin, range)
        }
        Err(error) => Err(at("joining the namespace", pin)(error)),
    }
}

/// The kernel's settings of the netwall's namespace, under `/proc/sys/net`.
/// A new namespace copies the IPv4 settings of the machine's first
/// namespace, forwarding among them. The netwall forwards nothing until
/// pamird has applied its table, takes no redirect or source route, sends no
/// redirect, and carries no IPv6. A kernel booted with `ipv6.disable=1` has
/// no IPv6 settings, and no IPv6 to turn off.
const SETTINGS: [(&str, &str); 9] = [
    ("ipv4/ip_forward", "0"),
    ("ipv4/conf/all/accept_source_route", "0"),
    ("ipv4/conf/default/accept_source_route", "0"),
    ("ipv4/conf/all/accept_redirects", "0"),
    ("ipv4/conf/default/accept_redirects", "0"),
    ("ipv4/conf/all/send_redirects", "0"),
    ("ipv4/conf/default/send_redirects", "0"),
    ("ipv6/conf/all/disable_ipv6", "1"),
    ("ipv6/conf/default/disable_ipv6", "1"),
];

/// Makes a namespace on the calling thread, writes its kernel's settings,
/// sets its loopback, pins it, and returns the thread to the host's
/// namespace.
fn make(pin: &Path, range: Range) -> Result<OwnedFd, NamespaceError> {
    let home = File::open(THREAD_NAMESPACE).map_err(at("opening", THREAD_NAMESPACE))?;
    #[expect(
        unsafe_code,
        reason = "rustix offers unshare only as unsafe, for the sake of other flags"
    )]
    // SAFETY: the flag makes a network namespace for the calling thread
    // alone. Only the flags that unshare a descriptor table or a filesystem
    // context can take anything away from another thread, and neither is
    // given.
    let unshared = unsafe { unshare_unsafe(UnshareFlags::NEWNET) };
    unshared.map_err(|error| at("making a network namespace", pin)(error.into()))?;
    let home = Home(home);
    let made = (|| -> Result<(), NamespaceError> {
        for (setting, value) in SETTINGS {
            let path = Path::new("/proc/sys/net").join(setting);
            match fs::write(&path, value) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == ErrorKind::NotFound && setting.starts_with("ipv6/") => {}
                Err(error) => return Err(at("writing", &path)(error)),
            }
        }
        correct_loopback(range.resolver())?;
        // The bind needs a file at the pin. A FIFO there, opened to read
        // without blocking, cannot hang the start.
        open(
            pin,
            OFlags::RDONLY | OFlags::CREATE | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .map_err(|error| at("making the pin", pin)(error.into()))?;
        mount_bind(THREAD_NAMESPACE, pin)
            .map_err(|error| at("binding the namespace onto the pin", pin)(error.into()))?;
        Ok(())
    })();
    drop(home);
    made?;
    open(
        pin,
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| at("opening the pin", pin)(error.into()))
}

/// Brings the calling thread's loopback to what the netwall needs.
fn correct_loopback(resolver: Ipv4Addr) -> Result<(), NamespaceError> {
    let mut socket = Socket::open(Family::Route, 0).map_err(NetlinkError::from)?;
    let loopback =
        Link::read(&socket.get(&get_link("lo"))?.message())?.ok_or(NetlinkError::NoObject)?;
    let mut addresses = Vec::new();
    for message in socket.dump(&dump_addresses())? {
        if message.kind == RTM_NEWADDR
            && let Some(address) = Address::read(&message.message())?
            && address.device == loopback.index
        {
            addresses.push(host_address(&address));
        }
    }
    for change in loopback_changes(loopback.up, &addresses, resolver) {
        match change {
            LoopbackChange::SetUp => socket.ask(&set_up(loopback.index))?,
            LoopbackChange::AddResolver(address) => {
                socket.ask(&new_address(loopback.index, address, 32, None))?;
            }
            LoopbackChange::Remove(held) => {
                // Removing a primary address also removes its secondaries in
                // the same subnet, so one listed after it may be gone.
                match socket.ask(&delete_address(
                    loopback.index,
                    held.local,
                    held.address,
                    held.length,
                )) {
                    Ok(()) | Err(NetlinkError::Kernel(Errno::ADDRNOTAVAIL)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

/// Names the step and the path of a failed system call.
fn at(step: &'static str, path: impl AsRef<Path>) -> impl FnOnce(io::Error) -> NamespaceError {
    let path = path.as_ref().to_path_buf();
    move |error| NamespaceError::Io { step, path, error }
}

/// The netwall's namespace could not be made or found.
#[derive(Debug)]
pub enum NamespaceError {
    /// A system call failed.
    Io {
        /// The step being done.
        step: &'static str,
        /// The path of the step.
        path: PathBuf,
        /// The failure.
        error: io::Error,
    },
    /// A netlink request on the namespace's loopback failed.
    Netlink(NetlinkError),
}

impl Display for NamespaceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            NamespaceError::Io { step, path, error } => {
                write!(formatter, "{step} {}: {error}", path.display())
            }
            NamespaceError::Netlink(error) => {
                write!(formatter, "the namespace's loopback: {error}")
            }
        }
    }
}

impl Error for NamespaceError {}

impl From<NetlinkError> for NamespaceError {
    fn from(error: NetlinkError) -> NamespaceError {
        NamespaceError::Netlink(error)
    }
}

impl From<ReadError> for NamespaceError {
    fn from(error: ReadError) -> NamespaceError {
        NamespaceError::Netlink(NetlinkError::Read(error))
    }
}
