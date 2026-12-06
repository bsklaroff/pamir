//! A node's range: the private `/16` from which the netwall's addresses and
//! every `internet` pod's address come, and the addresses it yields.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    net::Ipv4Addr,
    str::FromStr,
};

use crate::{Prefix, PrefixError};

/// The blocks that may hold a range. Each is in the netwall's list of
/// non-public destinations, so the netwall drops each end of the link as a
/// destination. Each block holds a `/16`.
const BLOCKS: [Prefix; 4] = [
    Prefix::constant([10, 0, 0, 0], 8),
    Prefix::constant([100, 64, 0, 0], 10),
    Prefix::constant([172, 16, 0, 0], 12),
    Prefix::constant([192, 168, 0, 0], 16),
];

/// A node's range: a `/16` inside one of the private blocks. Its first
/// `/24` holds the resolver's address and the link between the netwall and
/// the host, and each later `/24` is a block of 128 pairs. One namespace's
/// `internet` pods take their addresses from a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range(Prefix);

impl Range {
    /// The range a node has unless its settings name another.
    pub const DEFAULT: Range = Range(Prefix::constant([10, 250, 0, 0], 16));

    /// The range that is `prefix`. It refuses a prefix of another length,
    /// and one outside the private blocks.
    pub fn new(prefix: Prefix) -> Result<Range, RangeError> {
        if prefix.length() != 16 {
            return Err(RangeError::Length(prefix));
        }
        if !BLOCKS.iter().any(|block| block.contains(prefix)) {
            return Err(RangeError::Outside(prefix));
        }
        Ok(Range(prefix))
    }

    /// The range as a prefix.
    pub fn prefix(self) -> Prefix {
        self.0
    }

    /// The resolver's address: the range's first address but one, held on
    /// the netwall's loopback.
    pub fn resolver(self) -> Ipv4Addr {
        self.address(1)
    }

    /// The netwall's end of the link, on `up`.
    pub fn netwall_link(self) -> Ipv4Addr {
        self.address(2)
    }

    /// The host's end of the link, on `pamir0`.
    pub fn host_link(self) -> Ipv4Addr {
        self.address(3)
    }

    /// The link's prefix, a `/31` holding both of its ends.
    pub fn link(self) -> Prefix {
        Prefix::containing(self.netwall_link(), 31)
    }

    /// The block of 128 pairs that `block` names.
    pub fn block(self, block: BlockNumber) -> Prefix {
        Prefix::containing(self.address(u32::from(block.0) << 8), 24)
    }

    /// The pair of addresses that `pair` names in `block`.
    pub fn pair(self, block: BlockNumber, pair: PairNumber) -> Pair {
        let netwall = self.address((u32::from(block.0) << 8) | (u32::from(pair.0) << 1));
        Pair {
            netwall,
            pod: Ipv4Addr::from(u32::from(netwall) + 1),
        }
    }

    /// The block and the pair that hold `address` as the pod's end, if any
    /// do.
    pub fn pair_of(self, address: Ipv4Addr) -> Option<(BlockNumber, PairNumber)> {
        if !self.0.contains_address(address) {
            return None;
        }
        let offset = u32::from(address) - u32::from(self.0.network());
        let block = BlockNumber::new(u8::try_from(offset >> 8).ok()?)?;
        let low = u8::try_from(offset & 0xff).ok()?;
        if low % 2 == 0 {
            return None;
        }
        Some((block, PairNumber::new(low >> 1)?))
    }

    /// The range's address at `offset` from its first.
    fn address(self, offset: u32) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.0.network()) + offset)
    }
}

impl Display for Range {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl FromStr for Range {
    type Err = RangeError;

    fn from_str(text: &str) -> Result<Range, RangeError> {
        Range::new(text.parse().map_err(RangeError::Prefix)?)
    }
}

/// A range that could not be made or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeError {
    /// The text is not a prefix.
    Prefix(PrefixError),
    /// The prefix is not a `/16`.
    Length(Prefix),
    /// The prefix is outside the private blocks.
    Outside(Prefix),
}

impl Display for RangeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            RangeError::Prefix(error) => write!(formatter, "{error}"),
            RangeError::Length(prefix) => write!(formatter, "{prefix} is not a /16"),
            RangeError::Outside(prefix) => write!(
                formatter,
                "{prefix} is outside 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, and 192.168.0.0/16"
            ),
        }
    }
}

impl Error for RangeError {}

/// The number of a block of 128 pairs in a range, from 1 to 255. Block 0
/// holds the resolver's address and the link, and gives no pod a pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockNumber(u8);

impl BlockNumber {
    /// The first block that may give a pod a pair.
    pub const FIRST: BlockNumber = BlockNumber(1);

    /// The last block.
    pub const LAST: BlockNumber = BlockNumber(255);

    /// The block numbered `number`, if it is from 1 to 255.
    pub fn new(number: u8) -> Option<BlockNumber> {
        (number != 0).then_some(BlockNumber(number))
    }

    /// The block's number.
    pub fn get(self) -> u8 {
        self.0
    }
}

/// The number of a pair in a block, from 0 to 127.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PairNumber(u8);

impl PairNumber {
    /// The last pair of a block.
    pub const LAST: PairNumber = PairNumber(127);

    /// The pair numbered `number`, if it is from 0 to 127.
    pub fn new(number: u8) -> Option<PairNumber> {
        (number <= 127).then_some(PairNumber(number))
    }

    /// The pair's number.
    pub fn get(self) -> u8 {
        self.0
    }
}

/// A pod's pair of addresses: a `/31` that joins the netwall's end of the
/// pod's veth to the pod's end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pair {
    /// The even address, on the netwall's end of the veth. The pod's
    /// default route goes to it.
    pub netwall: Ipv4Addr,
    /// The odd address, on the pod's `eth0`.
    pub pod: Ipv4Addr,
}

impl Pair {
    /// The pair's `/31`.
    pub fn prefix(self) -> Prefix {
        Prefix::containing(self.netwall, 31)
    }
}
