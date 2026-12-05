//! The names that users of Pamir give to namespaces, pods, containers,
//! listeners, and upstreams, and the names a program in a pod looks up.
//!
//! Pamir puts a name of the first kind into file paths, so it must be a DNS
//! label. A label has no `/` and no `.`, so it cannot lead out of its
//! directory. See `docs/reference/internals/wire-format.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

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
        $name:ident, $maximum:literal, $hyphens:expr, [$($reserved:literal),*]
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
                match &*name {
                    $($reserved => Err(NameError::Reserved),)*
                    _ => Ok(Self(name)),
                }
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
    /// A dynamic pod's id or a static pod's name. The two share one space of
    /// names.
    PodName, 63, Hyphens::Any, []
}

name! {
    /// A container's name. `netshim` is the container Pamir adds to a pod.
    ContainerName, 63, Hyphens::Any, ["netshim"]
}

name! {
    /// A listener's or an upstream's name. `ingress` and `egress` are the
    /// sockets that join a pod's netshim to the relay.
    SocketName, 29, Hyphens::Any, ["ingress", "egress"]
}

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
             `-` and `_`, joined by single dots. It does not begin with `-`, and its last label \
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
