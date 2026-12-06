//! An IPv4 prefix, and the merge that turns a list of prefixes into the
//! shortest sorted list covering the same addresses.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    net::Ipv4Addr,
    str::FromStr,
};

/// An IPv4 prefix: an address whose bits past the length are zero, and the
/// length. A prefix of length 32 is one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Prefix {
    network: Ipv4Addr,
    length: u8,
}

impl Prefix {
    /// A prefix written in the code, whose host bits are zero.
    pub(crate) const fn constant(octets: [u8; 4], length: u8) -> Prefix {
        Prefix {
            network: Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]),
            length,
        }
    }

    /// The prefix of `length` bits at `network`. It refuses a length past
    /// 32, and an address with a bit set past the length. Such an address
    /// would name a prefix other than the one written.
    pub fn new(network: Ipv4Addr, length: u8) -> Result<Prefix, PrefixError> {
        if length > 32 {
            return Err(PrefixError::Length(length));
        }
        let prefix = Prefix::containing(network, length);
        if prefix.network != network {
            return Err(PrefixError::HostBits { network, length });
        }
        Ok(prefix)
    }

    /// The prefix of `length` bits that holds `address`, its host bits
    /// cleared. A length past 32 is taken as 32.
    pub fn containing(address: Ipv4Addr, length: u8) -> Prefix {
        let length = length.min(32);
        Prefix {
            network: Ipv4Addr::from(u32::from(address) & mask(length)),
            length,
        }
    }

    /// The prefix that is one address.
    pub fn address(address: Ipv4Addr) -> Prefix {
        Prefix::containing(address, 32)
    }

    /// The prefix's first address.
    pub fn network(self) -> Ipv4Addr {
        self.network
    }

    /// The prefix's length in bits.
    pub fn length(self) -> u8 {
        self.length
    }

    /// The prefix's last address.
    pub fn last(self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.network) | !mask(self.length))
    }

    /// Returns `true` if every address of `other` is in this prefix.
    pub fn contains(self, other: Prefix) -> bool {
        self.length <= other.length && Prefix::containing(other.network, self.length) == self
    }

    /// Returns `true` if `address` is in this prefix.
    pub fn contains_address(self, address: Ipv4Addr) -> bool {
        self.contains(Prefix::address(address))
    }

    /// The prefixes that cover this prefix's addresses but those of
    /// `others`, in address order. A prefix that no other shares an
    /// address with is whole, one that another holds is gone, and any other
    /// is split in its two halves.
    pub(crate) fn without(self, others: &[Prefix]) -> Vec<Prefix> {
        if others.iter().any(|other| other.contains(self)) {
            return Vec::new();
        }
        if self.length == 32 || !others.iter().any(|other| self.contains(*other)) {
            return vec![self];
        }
        let length = self.length + 1;
        let high = Ipv4Addr::from(u32::from(self.network) | (1 << (32 - u32::from(length))));
        let mut rest = Prefix::containing(self.network, length).without(others);
        rest.extend(Prefix::containing(high, length).without(others));
        rest
    }
}

/// The mask of a prefix of `length` bits. The length is at most 32.
fn mask(length: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(length)).unwrap_or(0)
}

/// Prints the prefix as `nft` does: an address alone for a length of 32,
/// and `address/length` otherwise.
impl Display for Prefix {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        if self.length == 32 {
            write!(formatter, "{}", self.network)
        } else {
            write!(formatter, "{}/{}", self.network, self.length)
        }
    }
}

/// Reads `address/length`, or an address alone as a prefix of length 32.
impl FromStr for Prefix {
    type Err = PrefixError;

    fn from_str(text: &str) -> Result<Prefix, PrefixError> {
        let (address, length) = match text.split_once('/') {
            Some((address, length)) => (address, Some(length)),
            None => (text, None),
        };
        let network = address
            .parse::<Ipv4Addr>()
            .map_err(|_| PrefixError::Malformed(text.to_owned()))?;
        let length = match length {
            None => 32,
            Some(length) => {
                if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(PrefixError::Malformed(text.to_owned()));
                }
                length
                    .parse::<u8>()
                    .map_err(|_| PrefixError::Malformed(text.to_owned()))?
            }
        };
        Prefix::new(network, length)
    }
}

/// A prefix that could not be made or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixError {
    /// The text is not an IPv4 address with an optional `/length`.
    Malformed(String),
    /// The length is past 32.
    Length(u8),
    /// The address has a bit set past the length.
    HostBits {
        /// The address as written.
        network: Ipv4Addr,
        /// The length as written.
        length: u8,
    },
}

impl Display for PrefixError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            PrefixError::Malformed(text) => {
                write!(formatter, "`{text}` is not an IPv4 address or prefix")
            }
            PrefixError::Length(length) => {
                write!(formatter, "a prefix's length is at most 32, not {length}")
            }
            PrefixError::HostBits { network, length } => write!(
                formatter,
                "{network}/{length} has bits set past its length: the prefix is {}",
                Prefix::containing(*network, *length)
            ),
        }
    }
}

impl Error for PrefixError {}

/// Turns any list of prefixes into the shortest list that covers the same
/// addresses, sorted by address. Two prefixes that overlap or sit side by
/// side become one where a prefix covers both. An nftables interval set
/// refuses two entries that overlap, and the same facts then render the
/// same text.
pub fn merge(prefixes: impl IntoIterator<Item = Prefix>) -> Vec<Prefix> {
    let mut spans: Vec<(u64, u64)> = prefixes
        .into_iter()
        .map(|prefix| {
            (
                u64::from(u32::from(prefix.network)),
                u64::from(u32::from(prefix.last())),
            )
        })
        .collect();
    spans.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (first, last) in spans {
        match joined.last_mut() {
            Some((_, end)) if first <= *end + 1 => *end = (*end).max(last),
            Some(_) | None => joined.push((first, last)),
        }
    }
    let mut merged = Vec::new();
    for (mut first, last) in joined {
        while first <= last {
            // The longest block that starts at `first` has as many host bits
            // as `first` has trailing zeros. It shrinks until it ends by
            // `last`.
            let mut length = 32 - first.trailing_zeros().min(32);
            while first + (1 << (32 - length)) - 1 > last {
                length += 1;
            }
            let network = Ipv4Addr::from(u32::try_from(first).unwrap_or(u32::MAX));
            merged.push(Prefix::containing(
                network,
                u8::try_from(length).unwrap_or(32),
            ));
            first += 1 << (32 - length);
        }
    }
    merged
}
