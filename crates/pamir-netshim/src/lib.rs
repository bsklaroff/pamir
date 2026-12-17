//! netshim runs in a container of each pod that carries connections. It binds
//! the pod's sockets, and moves their bytes to and from the relay through the
//! two sockets in the netshim directory.
//!
//! It runs under the pod's runtime: runc or gVisor. Under gVisor each system
//! call is costly, so netshim runs on one thread, in a
//! [`LocalSet`](tokio::task::LocalSet), and makes no system call while idle.
//! Its state has no lock. It is statically linked, so its image holds that one
//! file and nothing else.
//!
//! The library takes what it serves as values, and `main` reads its arguments,
//! binds the loopback sockets at their fixed ports, and calls it. See
//! `docs/reference/internals/netshim.md`.

mod control;
pub mod egress;
mod files;
mod ingress;
pub mod lookup;
pub mod names;
pub mod rules;
mod say;
mod upstreams;
mod watch;

use std::{
    cell::{Cell, RefCell},
    error::Error,
    fmt::{self, Display, Formatter},
    fs::File,
    future::pending,
    io::{self, Read},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use pamir_identifiers::{Hostname, RelaySocket, SocketName};
use pamir_wire_protocol::{
    carry::Connection,
    definitions::{Definitions, DefinitionsError, Listener, ListenerForm},
    frame::{NetshimOpen, Version},
    pool::{Pool, PoolSettings},
    socket::{Stream, write_all},
};
use rustix::io::Errno;
use tokio::{
    net::{TcpListener, UdpSocket, UnixStream},
    select,
    sync::Notify,
    task::coop::consume_budget,
    time::sleep,
};

pub use control::{Asking, Ended};
pub use say::say;

use crate::{
    ingress::Ingress,
    names::{Names, Refused},
    say::{Fault, Faults},
    upstreams::Upstreams,
    watch::Watch,
};

/// The most bytes a definitions file may have. pamird takes a pod of at most
/// 512 listeners and upstreams together, and each has a definition of a few
/// bytes and a name of at most 29, so the largest file is a small part of
/// this, and netshim never refuses a pod that pamird took.
pub const MAXIMUM_DEFINITIONS_LENGTH: u64 = 256 * 1024;

/// The size of each pipe netshim makes where the pod's kernel is its own. Under
/// gVisor each call is trapped, and a larger pipe carries more for each pair
/// of calls.
const OWN_KERNEL_PIPE_SIZE: usize = 1024 * 1024;

/// An error reading a pod's definitions file.
#[derive(Debug)]
pub enum DefinitionsFileError {
    Io(io::Error),
    /// The file has more than [`MAXIMUM_DEFINITIONS_LENGTH`] bytes.
    TooLarge,
    Unread(DefinitionsError),
}

impl Display for DefinitionsFileError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => Display::fmt(error, formatter),
            Self::TooLarge => write!(
                formatter,
                "the file has more than {MAXIMUM_DEFINITIONS_LENGTH} bytes"
            ),
            Self::Unread(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for DefinitionsFileError {}

/// Reads the definitions file in `netshim_directory`, refusing one longer
/// than [`MAXIMUM_DEFINITIONS_LENGTH`].
pub fn read_definitions(netshim_directory: &Path) -> Result<Definitions, DefinitionsFileError> {
    let file = File::open(netshim_directory.join(Definitions::FILE_NAME))
        .map_err(DefinitionsFileError::Io)?;
    let mut bytes = Vec::new();
    file.take(MAXIMUM_DEFINITIONS_LENGTH + 1)
        .read_to_end(&mut bytes)
        .map_err(DefinitionsFileError::Io)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAXIMUM_DEFINITIONS_LENGTH {
        return Err(DefinitionsFileError::TooLarge);
    }
    Definitions::read(&bytes).map_err(DefinitionsFileError::Unread)
}

/// The first wait before netshim tries again something that failed.
const FIRST_WAIT: Duration = Duration::from_millis(100);

/// The longest wait before netshim tries again something that failed. A
/// recovered pod waits no longer than this. One that stays broken costs a few
/// calls each time for each thing that failed: a directory that many files
/// need is looked at once, and its files are not tried while it fails.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// The waits between tries of something that failed: 100 ms, doubling each
/// time, and at most 10 s. A success starts them again from 100 ms.
#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Backoff {
        Backoff { next: FIRST_WAIT }
    }
}

impl Backoff {
    /// The wait before the next try, after a failure.
    fn failed(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(LONGEST_WAIT);
        wait
    }

    fn succeeded(&mut self) {
        self.next = FIRST_WAIT;
    }
}

/// Decides what a failed `accept` means for its listening socket. A failure of
/// one connection alone is passed over. A pod or a kernel short of what a
/// connection needs is waited out, on the listener's own `backoff`: the
/// connection stays in the queue, and a try at once would fail again. Any
/// other failure belongs to the socket itself, and is returned. The listener
/// starts the waits again once an `accept` succeeds.
async fn after_failed_accept(error: io::Error, backoff: &mut Backoff) -> io::Result<()> {
    if one_connection_failed(&error) {
        Ok(())
    } else if short_of_resources(&error) {
        sleep(backoff.failed()).await;
        Ok(())
    } else {
        Err(error)
    }
}

/// Whether `error` is the failure of the one connection an `accept` took, and
/// not of the listening socket. Linux gives a new TCP connection's pending
/// network error to the `accept` that takes it, and `accept(2)` says to try
/// again after one of these, as after `EAGAIN`. `EOPNOTSUPP` is also what a
/// socket that is not a stream socket gives each time, but netshim listens
/// only on stream sockets.
fn one_connection_failed(error: &io::Error) -> bool {
    let errno = error.raw_os_error().map(Errno::from_raw_os_error);
    [
        Errno::INTR,
        Errno::CONNABORTED,
        Errno::NETDOWN,
        Errno::PROTO,
        Errno::NOPROTOOPT,
        Errno::HOSTDOWN,
        Errno::NONET,
        Errno::HOSTUNREACH,
        Errno::OPNOTSUPP,
        Errno::NETUNREACH,
    ]
    .into_iter()
    .any(|failed| errno == Some(failed))
}

/// Whether `error` says the pod or the kernel is short of descriptors, memory,
/// or room. Such a shortage fails every call that needs one, for whatever
/// purpose. `ENOSPC` comes from a full tmpfs, and from `epoll_ctl` once the
/// user has as many watches as the kernel allows. tokio registers the socket an
/// `accept` takes inside the `accept`, so a failed registration is that
/// `accept`'s error.
fn short_of_resources(error: &io::Error) -> bool {
    let errno = error.raw_os_error().map(Errno::from_raw_os_error);
    [
        Errno::MFILE,
        Errno::NFILE,
        Errno::NOBUFS,
        Errno::NOMEM,
        Errno::NOSPC,
    ]
    .into_iter()
    .any(|short| errno == Some(short))
}

/// The pod netshim serves.
#[derive(Debug)]
pub struct Pod {
    /// The netshim directory: a directory on the host, bind-mounted into the
    /// netshim container alone, that holds the definitions, the relay's two
    /// sockets, and the names file.
    pub netshim_directory: PathBuf,
    /// The pod's `/run/pod`, where its listeners' and upstreams' files are.
    pub files: PathBuf,
    pub definitions: Definitions,
    /// Whether the pod's kernel is its own. Only a program inside the pod
    /// reaches such a kernel, and netshim grows its pipes there.
    pub own_kernel: bool,
    /// The sockets and names netshim needs where the pod has an egress proxy.
    pub egress: Option<Egress>,
}

/// The two loopback sockets where the pod's rules send its connections and
/// lookups, and the names netshim has given addresses.
#[derive(Debug)]
pub struct Egress {
    pub dialed: TcpListener,
    pub lookups: UdpSocket,
    pub names: Names,
}

/// An error that keeps netshim from starting.
#[derive(Debug)]
pub enum StartError {
    /// The watch on `/run/pod` could not be added.
    Watch(io::Error),
    /// `/run/pod` could not be opened, or its staging directory made.
    Files(io::Error),
    /// An upstream's directory or its file at start could not be made.
    Upstream {
        upstream: SocketName,
        error: io::Error,
    },
    /// `ingress.sock` could not be bound and moved into place.
    Ingress(io::Error),
}

impl Display for StartError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Watch(_) => formatter.write_str("cannot watch /run/pod"),
            Self::Files(_) => {
                formatter.write_str("cannot make netshim's staging directory in /run/pod")
            }
            Self::Upstream { upstream, .. } => {
                write!(formatter, "cannot make the file of upstream {upstream}")
            }
            Self::Ingress(_) => write!(formatter, "cannot bind {}", RelaySocket::Ingress.file()),
        }
    }
}

impl Error for StartError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Watch(error)
            | Self::Files(error)
            | Self::Upstream { error, .. }
            | Self::Ingress(error) => Some(error),
        }
    }
}

/// A fault that ends netshim.
#[derive(Debug)]
pub enum ServeError {
    /// The watch on `/run/pod` failed.
    Watch(io::Error),
    /// The watch on `/run/pod` was taken off, as when the directory went.
    WatchLost,
    /// `ingress.sock` failed for good.
    Ingress(io::Error),
    /// The socket for dialed connections failed for good.
    Dialed(io::Error),
    /// The socket for lookups failed for good.
    Lookups(io::Error),
}

impl Display for ServeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Watch(_) => formatter.write_str("the watch on /run/pod failed"),
            Self::WatchLost => formatter.write_str("the watch on /run/pod was lost"),
            Self::Ingress(_) => write!(formatter, "{} failed", RelaySocket::Ingress.file()),
            Self::Dialed(_) => formatter.write_str("the socket for dialed connections failed"),
            Self::Lookups(_) => formatter.write_str("the socket for lookups failed"),
        }
    }
}

impl Error for ServeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Watch(error)
            | Self::Ingress(error)
            | Self::Dialed(error)
            | Self::Lookups(error) => Some(error),
            Self::WatchLost => None,
        }
    }
}

/// A netshim that has started: its watch on, its upstreams made, and
/// `ingress.sock` in place.
#[derive(Debug)]
pub struct Netshim {
    shared: Rc<Shared>,
    watch: Watch,
    ingress: Ingress,
    egress: Option<(TcpListener, UdpSocket)>,
}

impl Netshim {
    /// Starts serving `pod`, in the order that a program in the pod needs:
    /// the watch on `/run/pod` and a look at what is bound, the upstreams'
    /// files, and last `ingress.sock`, whose move into place is netshim's
    /// signal that it is ready. Its tasks are spawned on the current
    /// [`LocalSet`](tokio::task::LocalSet), so it must be called on one.
    pub fn start(pod: Pod) -> Result<Netshim, StartError> {
        let Pod {
            netshim_directory,
            files,
            definitions,
            own_kernel,
            egress,
        } = pod;
        let (names, egress) = match egress {
            Some(Egress {
                dialed,
                lookups,
                names,
            }) => (Some(RefCell::new(names)), Some((dialed, lookups))),
            None => (None, None),
        };
        let mut listeners: Vec<(Listener, bool)> = definitions
            .listeners()
            .iter()
            .map(|listener| (listener.clone(), false))
            .collect();
        listeners.sort_by(|(one, _), (other, _)| one.name.cmp(&other.name));
        let shared = Rc::new(Shared {
            netshim_directory,
            files: Rc::from(files),
            definitions,
            pool: Pool::new(PoolSettings {
                pipe_size: own_kernel.then_some(OWN_KERNEL_PIPE_SIZE),
                close_spare_when_idle: true,
            }),
            faults: Faults::default(),
            listeners: RefCell::new(listeners),
            refused: Cell::new(0),
            changed: Notify::new(),
            names,
            upstreams: RefCell::new(Upstreams::default()),
            ingress: RefCell::new(ingress::State::default()),
            reconsider: Notify::new(),
            missing: Notify::new(),
        });
        let watch = Watch::new(&shared.files).map_err(StartError::Watch)?;
        let count = shared.listeners.borrow().len();
        for place in 0..count {
            shared.look_at(place);
        }
        upstreams::start(&shared)?;
        let ingress = Ingress::start(&shared.netshim_directory).map_err(StartError::Ingress)?;
        Ok(Netshim {
            shared,
            watch,
            ingress,
            egress,
        })
    }

    /// Serves until a fault that ends netshim.
    pub async fn serve(self) -> ServeError {
        let Netshim {
            shared,
            watch,
            ingress,
            egress,
        } = self;
        let egress = async {
            match egress {
                Some((dialed, lookups)) => select! {
                    error = egress::serve(&shared, dialed) => ServeError::Dialed(error),
                    error = lookup::serve(&shared, lookups) => ServeError::Lookups(error),
                },
                // A pod with no egress proxy has nothing here that can fail.
                None => pending().await,
            }
        };
        select! {
            error = watch.run(&shared) => error,
            error = ingress.serve(&shared) => error,
            error = upstreams::bind_again(&shared) => error,
            error = egress => error,
        }
    }
}

/// The state netshim's tasks share on its one thread.
#[derive(Debug)]
struct Shared {
    netshim_directory: PathBuf,
    /// The pod's `/run/pod`, one copy for every file netshim serves there.
    files: Rc<Path>,
    definitions: Definitions,
    pool: Pool,
    faults: Faults,
    /// Each listener, sorted by name, and whether its file is bound. A port
    /// listener has no file, and is never bound.
    listeners: RefCell<Vec<(Listener, bool)>>,
    /// The lookups refused at the names' limit and not yet told to the relay.
    refused: Cell<u32>,
    /// Woken when what the control connection reports has changed.
    changed: Notify,
    /// The names, where the pod has an egress proxy.
    names: Option<RefCell<Names>>,
    upstreams: RefCell<Upstreams>,
    ingress: RefCell<ingress::State>,
    /// Woken when netshim may have to move `ingress.sock` into place.
    reconsider: Notify,
    /// Woken when an upstream's file that should be there could not be bound.
    missing: Notify,
}

impl Shared {
    /// Looks at the file of the path listener named `listener`.
    fn look_at_listener(&self, listener: &str) {
        let place = self
            .listeners
            .borrow()
            .binary_search_by(|(defined, _)| defined.name.as_str().cmp(listener));
        if let Ok(place) = place {
            self.look_at(place);
        }
    }

    /// Looks at the file of the listener at `place`, where it is a path
    /// listener, and records whether a socket is bound there. A link to a
    /// socket is not one.
    fn look_at(&self, place: usize) {
        let mut listeners = self.listeners.borrow_mut();
        let Some((defined, bound)) = listeners.get_mut(place) else {
            return;
        };
        match defined.form {
            ListenerForm::Path => {}
            ListenerForm::Port(_) => return,
        }
        let now = files::is_socket(&self.files.join(files::socket_file(defined.name.as_str())));
        if *bound != now {
            *bound = now;
            self.changed.notify_one();
        }
    }

    /// Looks at every listener's file. A pod may define tens of thousands of
    /// listeners, so each look first spends one unit of tokio's budget.
    async fn look_at_every_listener(&self) {
        let count = self.listeners.borrow().len();
        for place in 0..count {
            consume_budget().await;
            self.look_at(place);
        }
    }

    /// The form of the listener named `listener`, where the definitions hold
    /// it.
    fn form(&self, listener: &SocketName) -> Option<ListenerForm> {
        let listeners = self.listeners.borrow();
        let place = listeners
            .binary_search_by(|(defined, _)| defined.name.cmp(listener))
            .ok()?;
        listeners.get(place).map(|(defined, _)| defined.form)
    }

    /// The address for a looked-up name, or `None` where it is refused. A
    /// refusal at the limit is counted for the relay.
    fn address(&self, name: &Hostname) -> Option<Ipv4Addr> {
        let names = self.names.as_ref()?;
        let given = names.borrow_mut().address(name);
        match given {
            Ok(address) => Some(address),
            Err(Refused::AtLimit { limit }) => {
                self.refused.set(self.refused.get().saturating_add(1));
                self.changed.notify_one();
                self.faults.first(
                    Fault::NameAtLimit,
                    format_args!(
                        "netshim refused a new name at the pod's limit of {limit} names, and \
                         counts each refusal for the relay from here on"
                    ),
                );
                None
            }
            Err(Refused::NotRecorded(error)) => {
                self.faults.first(
                    Fault::NameNotRecorded,
                    format_args!("netshim refused a new name it could not record: {error}"),
                );
                None
            }
        }
    }

    /// Opens a connection to the relay for `near`, writes `frame`, and
    /// carries. A relay that refuses closes `near`.
    async fn open_to_relay(&self, near: impl Stream, frame: NetshimOpen) {
        let Ok(relay) =
            UnixStream::connect(self.netshim_directory.join(RelaySocket::Egress.file())).await
        else {
            return;
        };
        let mut bytes = Vec::new();
        frame.write(Version::CURRENT, &mut bytes);
        if write_all(&relay, &bytes).await.is_err() {
            return;
        }
        Connection::new(near, relay).carry(self.pool.clone()).await;
    }
}
