//! A type for each kind of name that comes from users: the names they give to
//! namespaces, pods, containers, listeners, and upstreams, the host names
//! their programs look up, and the paths on the host they name.
//!
//! Pamir puts a name of the first kind into file paths, so it must be a DNS
//! label. A label has no `/` and no `.`, so it cannot lead out of its
//! directory. Beside these are a run of a pod, which Pamir numbers, and the
//! names of the files that pamird and its services find each other's things
//! by. See `docs/reference/internals/identifiers.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    path::Path,
    str::FromStr,
};

mod run;

pub use run::{NamespaceSocket, Printer, RELAY_USER, Run, RunNumber, RunNumberError, Stream};

// A program in a pod opens `/run/pod/<upstream>/<pod>.sock`. A unix socket's
// path holds 107 bytes, and the longest names fill it exactly.
const _: () = assert!(
    "/run/pod/".len()
        + SocketName::MAXIMUM_LENGTH
        + "/".len()
        + PodName::MAXIMUM_LENGTH
        + ".sock".len()
        == 107
);

/// An error parsing a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    /// The text is not a DNS label of the kind's length.
    Invalid { maximum: usize },
    /// The name is reserved for Pamir's own use.
    Reserved,
    /// A namespace's name has two hyphens in a row.
    Hyphens,
}

impl Display for NameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { maximum } => write!(
                formatter,
                "a name of this kind has 1 to {maximum} lowercase letters, digits, and `-`, and \
                 begins and ends with a letter or a digit"
            ),
            Self::Reserved => formatter.write_str("the name is reserved for Pamir's own use"),
            Self::Hyphens => formatter.write_str("a namespace's name has no two hyphens in a row"),
        }
    }
}

impl Error for NameError {}

/// The hyphens a kind of name takes in a row.
#[derive(Clone, Copy)]
enum Hyphens {
    /// Any number of hyphens in a row.
    Any,
    /// One hyphen at a time. A name with `--` is refused.
    Single,
}

/// Reads `bytes` as a DNS label of at most `maximum` characters, with the
/// hyphens its kind takes.
fn label(bytes: &[u8], maximum: usize, hyphens: Hyphens) -> Result<Box<str>, NameError> {
    let is_label = (1..=maximum).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        && !bytes.starts_with(b"-")
        && !bytes.ends_with(b"-");
    if !is_label {
        return Err(NameError::Invalid { maximum });
    }
    match hyphens {
        Hyphens::Any => {}
        Hyphens::Single => {
            if bytes.windows(2).any(|pair| pair == b"--") {
                return Err(NameError::Hyphens);
            }
        }
    }
    Ok(bytes.iter().map(|byte| char::from(*byte)).collect())
}

macro_rules! name {
    (
        $(#[$documentation:meta])*
        $name:ident, $maximum:literal, $hyphens:expr, [$($reserved:expr),*]
    ) => {
        $(#[$documentation])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Box<str>);

        impl $name {
            pub const MAXIMUM_LENGTH: usize = $maximum;

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = NameError;

            fn try_from(bytes: &[u8]) -> Result<Self, NameError> {
                let name = label(bytes, Self::MAXIMUM_LENGTH, $hyphens)?;
                if [$($reserved),*].contains(&&*name) {
                    return Err(NameError::Reserved);
                }
                Ok(Self(name))
            }
        }

        impl FromStr for $name {
            type Err = NameError;

            fn from_str(text: &str) -> Result<Self, NameError> {
                Self::try_from(text.as_bytes())
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

name! {
    /// A namespace's name. The name has no two hyphens in a row. A namespace's
    /// containerd namespace is `pamir-` and this name, and containerd refuses
    /// a namespace with `--` in it.
    Namespace, 63, Hyphens::Single, []
}

impl Namespace {
    /// The name of the machine's own namespace.
    pub const SYSTEM: &str = "system";

    /// Returns `true` if this is the machine's own namespace.
    pub fn is_system(&self) -> bool {
        self.as_str() == Self::SYSTEM
    }
}

name! {
    /// A pod's name. An operator pod's and a tenant pod's share one space of
    /// names.
    PodName, 63, Hyphens::Any, []
}

name! {
    /// A container's name. `netshim` is the container Pamir adds to a pod.
    ContainerName, 63, Hyphens::Any, ["netshim"]
}

name! {
    /// A listener's or an upstream's name. The names of the two
    /// [`RelaySocket`]s are reserved.
    SocketName, 29, Hyphens::Any, [RelaySocket::Ingress.name(), RelaySocket::Egress.name()]
}

/// A socket in a pod's netshim directory that joins the pod's netshim to the
/// relay.
/// [`SocketName`] reserves each one's name, so no listener or upstream is
/// named after one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelaySocket {
    /// `egress.sock`. The relay listens, and netshim connects for each
    /// connection a program in the pod opens.
    Egress,
    /// `ingress.sock`. netshim listens, and the relay connects for each
    /// connection it delivers into the pod and for the control connection.
    Ingress,
}

impl RelaySocket {
    /// The name the socket reserves.
    pub fn name(self) -> &'static str {
        self.name_and_file().0
    }

    /// The socket's file in the netshim directory.
    pub fn file(self) -> &'static str {
        self.name_and_file().1
    }

    fn name_and_file(self) -> (&'static str, &'static str) {
        match self {
            Self::Egress => ("egress", "egress.sock"),
            Self::Ingress => ("ingress", "ingress.sock"),
        }
    }
}

/// The loopback port where netshim takes the connections a pod's programs
/// dial, where the pod has an egress proxy. The pod's rules send it each TCP
/// connection that is not for `127.0.0.0/8`. netshim holds the port, so no
/// program in such a pod can listen there.
pub const NETSHIM_DIAL_PORT: u16 = 10301;

/// The loopback port where netshim answers a pod's lookups, where the pod has
/// an egress proxy. The pod's rules send it each UDP datagram for port 53 that
/// is not for `127.0.0.0/8`.
pub const NETSHIM_LOOKUP_PORT: u16 = 10302;

/// A name a program in a pod looked up: labels of 1 to 63 lowercase
/// letters, digits, `-`, and `_`, joined by single dots.
///
/// An egress proxy decides whether to allow a connection by this name, so the
/// name cannot hold anything an egress proxy's list could read two ways. Two
/// rules follow:
///
/// - The last label is never a number. A dialer would otherwise read a name
///   such as `127.1` or `0x7f000001` as an IPv4 address.
/// - The name never begins with `-`. A program given the name as an argument
///   would otherwise read it as an option.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hostname(Box<str>);

impl Hostname {
    /// The most bytes a name has. A DNS message cannot carry more.
    pub const MAXIMUM_LENGTH: usize = 253;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not a name a program could have looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostnameError;

impl Display for HostnameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a looked-up name has at most {} bytes: labels of 1 to 63 lowercase letters, digits, \
             `-`, and `_`, joined by single dots. It does not begin with `-`, and its last label \
             is not a number",
            Hostname::MAXIMUM_LENGTH
        )
    }
}

impl Error for HostnameError {}

impl TryFrom<&[u8]> for Hostname {
    type Error = HostnameError;

    fn try_from(bytes: &[u8]) -> Result<Self, HostnameError> {
        let is_label = |label: &[u8]| {
            (1..=63).contains(&label.len())
                && label
                    .iter()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        };
        let labels = || bytes.split(|byte| *byte == b'.');
        if bytes.len() > Self::MAXIMUM_LENGTH
            || bytes.starts_with(b"-")
            || !labels().all(is_label)
            || labels().next_back().is_none_or(is_number)
        {
            return Err(HostnameError);
        }
        Ok(Self(bytes.iter().map(|byte| char::from(*byte)).collect()))
    }
}

/// Whether a dialer would read a name's last label as a number, and so the
/// name as an IPv4 address: all digits, or `0x` and then hexadecimal digits.
fn is_number(label: &[u8]) -> bool {
    match label.strip_prefix(b"0x") {
        Some(hexadecimal) => hexadecimal.iter().all(u8::is_ascii_hexdigit),
        None => label.iter().all(u8::is_ascii_digit),
    }
}

impl FromStr for Hostname {
    type Err = HostnameError;

    fn from_str(text: &str) -> Result<Self, HostnameError> {
        Self::try_from(text.as_bytes())
    }
}

impl Display for Hostname {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An absolute path on the host, as a user or a worker gives it: a
/// namespace's host path prefix, a pod's host path mount, or the directory
/// of containerd's store. It is UTF-8, of at most 4,095 bytes, with no NUL,
/// and each part between its slashes is a name: never empty, `.`, or `..`.
///
/// Such a path names one place, and a path under another is under it part by
/// part, so a check that a mount lies under a prefix holds on the host. A
/// symbolic link under the prefix is for whatever opens the path to refuse.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostPath(Box<str>);

impl HostPath {
    /// The most bytes a path has. Linux's `PATH_MAX` is 4,096 with the NUL at
    /// the end of a path.
    pub const MAXIMUM_LENGTH: usize = 4095;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn as_path(&self) -> &Path {
        Path::new(&*self.0)
    }

    /// Whether the path is `prefix`, or lies under it.
    pub fn starts_with(&self, prefix: &HostPath) -> bool {
        self.as_path().starts_with(prefix.as_path())
    }
}

/// The text is not a path that names one place on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPathError;

impl Display for HostPathError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a host path is absolute, of at most {} bytes with no NUL, and no part of it is \
             empty, `.`, or `..`",
            HostPath::MAXIMUM_LENGTH
        )
    }
}

impl Error for HostPathError {}

impl FromStr for HostPath {
    type Err = HostPathError;

    fn from_str(text: &str) -> Result<Self, HostPathError> {
        let Some(parts) = text.strip_prefix('/') else {
            return Err(HostPathError);
        };
        let named = parts.is_empty()
            || parts
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
        if text.len() > Self::MAXIMUM_LENGTH || text.contains('\0') || !named {
            return Err(HostPathError);
        }
        Ok(Self(text.into()))
    }
}

impl Display for HostPath {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}
