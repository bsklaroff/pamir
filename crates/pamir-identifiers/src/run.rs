//! A run of a pod, and the names on the host that come from it and from its
//! namespace. pamird makes the directories, sockets, and FIFOs so named, and
//! the relay finds them by the same names.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use crate::{ContainerName, Namespace, PodName};

/// The relay's user, and its group of the same name. Install makes them, and
/// pamird gives the group the sockets the relay is to open.
pub const RELAY_USER: &str = "pamir-relay";

/// The number of one run of a pod. No two runs on a node share one, not even
/// two under a name whose pod was removed between them, so a run number is
/// taken from a count for the whole node and not for the pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunNumber(u64);

impl RunNumber {
    pub fn new(number: u64) -> Self {
        Self(number)
    }

    pub fn number(self) -> u64 {
        self.0
    }
}

/// The text is not a run number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunNumberError;

impl Display for RunNumberError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a run number is a count in decimal digits, with no 0 ahead of the others, that fits in \
             64 bits",
        )
    }
}

impl Error for RunNumberError {}

impl FromStr for RunNumber {
    type Err = RunNumberError;

    fn from_str(text: &str) -> Result<Self, RunNumberError> {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        if !digits || (text.starts_with('0') && text != "0") {
            return Err(RunNumberError);
        }
        text.parse().map(Self).map_err(|_| RunNumberError)
    }
}

impl Display for RunNumber {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

/// One run of a pod. It prints as `<namespace>.<pod>.<run_number>`, the name
/// of the run's socket directory, of the directory of its FIFOs, and of the
/// directory that receives its output, each under a root of its own. No name
/// holds a dot, so a directory's name comes apart one way only.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Run {
    pub namespace: Namespace,
    pub pod: PodName,
    pub number: RunNumber,
}

impl Display for Run {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.namespace, self.pod, self.number)
    }
}

/// A printer of output: one of the pod's containers, or the pod's netshim.
/// netshim's FIFOs are named `netshim`, and no container the pod's spec names
/// has that name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Printer {
    Container(ContainerName),
    Netshim,
}

impl Printer {
    /// The name of the FIFO, in the directory of the run's FIFOs, that takes
    /// one of the printer's two streams.
    pub fn fifo(&self, stream: Stream) -> String {
        let ending = match stream {
            Stream::Output => "stdout",
            Stream::Errors => "stderr",
        };
        format!("{self}.{ending}")
    }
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

/// One of a namespace's own sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NamespaceSocket {
    /// The management API, `api.sock`.
    Api,
    /// The registry, `registry.sock`.
    Registry,
}

impl NamespaceSocket {
    /// The socket's file in the namespace's directory, which is named for the
    /// namespace.
    pub fn file(self) -> &'static str {
        match self {
            Self::Api => "api.sock",
            Self::Registry => "registry.sock",
        }
    }
}
