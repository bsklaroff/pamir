//! The places on a host where Pamir's services meet: the directories they
//! keep things in, and the sockets pamird binds for its services. What is
//! under a directory is named by `pamir-identifiers`' types. A service takes
//! each place as a value, so that a test can give it another.

/// The directory of everything Pamir keeps while the machine runs. `/run` is
/// emptied at every boot.
pub const RUN: &str = "/run/pamir";

/// The root of each namespace's sockets, with a directory for each namespace.
pub const NAMESPACES: &str = "/run/pamir/ns";

/// The root of each run's socket directory. A socket directory holds the
/// relay's end of every connection, and only the pod's netshim mounts it.
///
/// A socket's path holds 107 bytes, and a socket directory's path does not
/// always leave room: with the longest names, `/run/pamir/sockets/` and a
/// run's name are 167 bytes before a socket's own name. So a socket in a run's
/// socket directory must be bound and connected to by the directory's
/// descriptor, as `/proc/self/fd/<descriptor>/<socket>`, and never by this
/// path.
pub const SOCKETS: &str = "/run/pamir/sockets";

/// The root of each run's FIFOs. Root owns it, and the relay opens the FIFOs
/// in it but cannot write to it.
pub const FIFOS: &str = "/run/pamir/output";

/// The root of the directories that hold each run's output. It is on disk, so
/// that what a pod printed is still there after the machine restarts.
pub const LOGS: &str = "/var/lib/pamir/logs";

/// The socket the relay dials, and then serves the relay API on.
pub const RELAY_API_SOCKET: &str = "/run/pamir/relay-api.sock";

/// The socket the registry dials, and then serves the registry API on.
pub const REGISTRY_API_SOCKET: &str = "/run/pamir/registry-api.sock";

/// The socket at which the relay asks pamird for the resolver's sockets.
pub const RESOLVER_SOCKET: &str = "/run/pamir/resolver.sock";
