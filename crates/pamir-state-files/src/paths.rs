//! The directories where the services leave files, and the places a run of a
//! pod has. pamird makes each place, and the relay works it out from the names
//! in the pod's file, by these functions, so the two cannot differ.
//!
//! Each function takes the root it works under as an argument, so that a test
//! can pass a temporary one. The constants are the directories a machine has.

use std::{
    fmt::{self, Display, Formatter},
    path::{Path, PathBuf},
};

use pamir_wire_format::name::{ContainerName, Namespace};

use crate::{Run, relay::NamespaceSocket};

/// The directory of the files pamird writes for the relay.
pub const RELAY: &str = "/run/pamir/relay";

/// The directory of the files pamird writes for the registry.
pub const REGISTRY: &str = "/run/pamir/registry";

/// The directory of the statuses the relay writes.
pub const RELAY_STATUS: &str = "/run/pamir/relay-status";

/// The root of each namespace's sockets, a directory for each.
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

/// A printer of output: one of the pod's containers, or the pod's netshim.
/// netshim's FIFOs are named `netshim`, and no container the pod's spec names
/// has that name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Printer {
    Container(ContainerName),
    Netshim,
}

impl Display for Printer {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Container(container) => Display::fmt(container, formatter),
            Self::Netshim => formatter.write_str("netshim"),
        }
    }
}

/// One of the two things a container prints, each through a FIFO of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stream {
    Output,
    Errors,
}

/// A run's directory under `root`: its socket directory under [`SOCKETS`],
/// the directory of its FIFOs under [`FIFOS`], or the directory of its output
/// under [`LOGS`]. Each is named by the run.
pub fn run_directory(root: &Path, run: &Run) -> PathBuf {
    root.join(run.to_string())
}

/// One of a run's FIFOs, for one printer and one stream.
pub fn fifo(fifos: &Path, run: &Run, printer: &Printer, stream: Stream) -> PathBuf {
    let ending = match stream {
        Stream::Output => "stdout",
        Stream::Errors => "stderr",
    };
    run_directory(fifos, run).join(format!("{printer}.{ending}"))
}

/// One of a namespace's own sockets.
pub fn namespace_socket(
    namespaces: &Path,
    namespace: &Namespace,
    socket: NamespaceSocket,
) -> PathBuf {
    let file = match socket {
        NamespaceSocket::Api => "api.sock",
        NamespaceSocket::Registry => "registry.sock",
    };
    namespaces.join(namespace.as_str()).join(file)
}
