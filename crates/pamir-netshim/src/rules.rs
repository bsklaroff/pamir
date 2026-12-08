//! The route and the rules that send a pod's connections and lookups to
//! netshim, where the pod's kernel is its own and only a program inside
//! reaches it, as under gVisor. Elsewhere pamird is to put the same route and
//! rules in place before netshim starts.
//!
//! The route is the default route through loopback, with no source, added
//! over netlink. The rules are the `nat` table that `iptables-legacy-restore`
//! writes for these two lines, set whole by one socket option:
//!
//! ```text
//! -A OUTPUT -p tcp ! -d 127.0.0.0/8 -j REDIRECT --to-ports 10301
//! -A OUTPUT -p udp ! -d 127.0.0.0/8 --dport 53 -j REDIRECT --to-ports 10302
//! ```
//!
//! gVisor takes the option on a UDP socket from a process that holds
//! `CAP_NET_ADMIN`, from its release 20261123.2.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    net::Ipv4Addr,
    os::fd::AsRawFd,
};

use libc::{IPPROTO_TCP, IPPROTO_UDP, SOL_IP, getsockopt, setsockopt, socklen_t};
use pamir_identifiers::{NETSHIM_DIAL_PORT, NETSHIM_LOOKUP_PORT};
use pamir_netlink_messages::{
    Answer, BuildError, ReadError, messages,
    route::{DeviceRoute, new_device_route},
};
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, send, socket_with,
};

/// The loopback device's index. Every network namespace gives loopback the
/// same one.
const LOOPBACK: u32 = 1;

/// An error setting the route or the rules.
#[derive(Debug)]
pub enum RulesError {
    Io(io::Error),
    Build(BuildError),
    Read(ReadError),
    /// The kernel refused the route.
    Refused {
        errno: u32,
    },
    /// The kernel sent no acknowledgment.
    NoAnswer,
}

impl Display for RulesError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => Display::fmt(error, formatter),
            Self::Build(error) => Display::fmt(error, formatter),
            Self::Read(error) => Display::fmt(error, formatter),
            Self::Refused { errno } => Display::fmt(
                &io::Error::from_raw_os_error(i32::try_from(*errno).unwrap_or(i32::MAX)),
                formatter,
            ),
            Self::NoAnswer => formatter.write_str("the kernel sent no answer"),
        }
    }
}

impl Error for RulesError {}

/// Adds the default route through loopback, with no source.
pub fn add_route() -> Result<(), RulesError> {
    let request = new_device_route(&DeviceRoute {
        destination: Ipv4Addr::UNSPECIFIED,
        length: 0,
        device: LOOPBACK,
        source: None,
    })
    .bytes(1)
    .map_err(RulesError::Build)?;
    let socket = socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|error| RulesError::Io(error.into()))?;
    send(&socket, &request, SendFlags::empty()).map_err(|error| RulesError::Io(error.into()))?;
    let mut answer = [0; 1024];
    let (length, _) = recv(&socket, &mut answer, RecvFlags::empty())
        .map_err(|error| RulesError::Io(error.into()))?;
    for message in messages(answer.get(..length).unwrap_or_default()) {
        match message
            .map_err(RulesError::Read)?
            .answer()
            .map_err(RulesError::Read)?
        {
            Some(Answer::Ack | Answer::Done) => return Ok(()),
            Some(Answer::Error { errno }) => return Err(RulesError::Refused { errno }),
            None => {}
        }
    }
    Err(RulesError::NoAnswer)
}

/// The option that replaces a table of the legacy tables whole.
const IPT_SO_SET_REPLACE: i32 = 64;

/// The option that reads what a table of the legacy tables holds.
const IPT_SO_GET_INFO: i32 = 64;

/// The bytes of `struct ipt_getinfo`.
const GET_INFO: usize = 84;

/// Where the count of entries is in `struct ipt_getinfo`.
const GET_INFO_ENTRIES: usize = 76;

/// Sets the two rules, replacing the `nat` table of the pod's kernel. The
/// kernel takes a replacement only with the count of entries the table has
/// now. A fresh table has 5 entries, and one where an earlier netshim set its
/// rules has more. So the count is read first, as `iptables` reads it.
#[expect(
    unsafe_code,
    reason = "the legacy tables are read and set by socket options no safe crate makes"
)]
pub fn set_rules() -> Result<(), RulesError> {
    let socket = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|error| RulesError::Io(error.into()))?;
    let mut info = [0_u8; GET_INFO];
    put(&mut info, 0, b"nat");
    let mut info_length = socklen_t::try_from(info.len()).unwrap_or(0);
    // SAFETY: `info` is a writable buffer of `info_length` bytes, and
    // `info_length` is a writable length. Both outlive the call.
    let got = unsafe {
        getsockopt(
            socket.as_raw_fd(),
            SOL_IP,
            IPT_SO_GET_INFO,
            info.as_mut_ptr().cast(),
            &raw mut info_length,
        )
    };
    if got != 0 {
        return Err(RulesError::Io(io::Error::last_os_error()));
    }
    let entries = info
        .get(GET_INFO_ENTRIES..GET_INFO_ENTRIES + 4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map_or(0, u32::from_ne_bytes);
    // The kernel writes the old table's counters here: a `struct xt_counters`,
    // two numbers, for each of its entries.
    let mut counters = vec![0_u64; 2 * usize::try_from(entries).unwrap_or(0)];
    let mut block = block();
    put(&mut block, NUM_COUNTERS, &entries.to_ne_bytes());
    let pointer = u64::try_from(counters.as_mut_ptr().expose_provenance()).unwrap_or(0);
    put(&mut block, COUNTERS, &pointer.to_ne_bytes());
    let length = socklen_t::try_from(block.len()).unwrap_or(0);
    // SAFETY: `block` is a readable buffer of `length` bytes. Its counters
    // pointer names `counters`, a writable buffer of `entries` counters. The
    // block asks that many back. Both outlive the call.
    let set = unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_IP,
            IPT_SO_SET_REPLACE,
            block.as_ptr().cast(),
            length,
        )
    };
    if set == 0 {
        Ok(())
    } else {
        Err(RulesError::Io(io::Error::last_os_error()))
    }
}

/// The bytes of `struct ipt_entry`, before its matches and its target.
const ENTRY: usize = 112;

/// The bytes of `struct ipt_replace`, before the table's entries.
const REPLACE: usize = 96;

/// Where the count of counters asked back is in `struct ipt_replace`.
const NUM_COUNTERS: usize = 84;

/// Where the counters pointer is in `struct ipt_replace`.
const COUNTERS: usize = 88;

/// The verdict that accepts a packet: `-NF_ACCEPT - 1`.
const ACCEPT: i32 = -2;

/// The entries of a fresh `nat` table: the four chains' policies and the end.
const FRESH_ENTRIES: u32 = 5;

/// The block `IPT_SO_SET_REPLACE` takes: the `nat` table with the two rules,
/// as `iptables-legacy-restore` writes it over a fresh table. Its counters
/// pointer is null. [`set_rules`] puts in the count of the table it replaces,
/// and the address of its buffer for that table's counters.
pub fn block() -> Vec<u8> {
    let accept = || entry(false, 0, &[], &standard(ACCEPT));
    let tcp = u16::try_from(IPPROTO_TCP).unwrap_or(6);
    let udp = u16::try_from(IPPROTO_UDP).unwrap_or(17);
    let entries = [
        // PREROUTING's policy.
        accept(),
        // INPUT's policy.
        accept(),
        entry(true, tcp, &[], &redirect(NETSHIM_DIAL_PORT)),
        entry(
            true,
            udp,
            &destination_port(53),
            &redirect(NETSHIM_LOOKUP_PORT),
        ),
        // OUTPUT's policy.
        accept(),
        // POSTROUTING's policy.
        accept(),
        // The end of the table.
        entry(false, 0, &[], &error_target("ERROR")),
    ];
    let mut offsets = Vec::new();
    let mut table = Vec::new();
    for entry in &entries {
        offsets.push(u32::try_from(table.len()).unwrap_or(u32::MAX));
        table.extend_from_slice(entry);
    }
    let at = |index: usize| offsets.get(index).copied().unwrap_or(0);
    // Each hook's first entry, and its policy, in the order PREROUTING,
    // INPUT, FORWARD, OUTPUT, and POSTROUTING. `nat` has no FORWARD.
    let hook_entry = [at(0), at(1), 0, at(2), at(5)];
    let underflow = [at(0), at(1), 0, at(4), at(5)];
    let mut block = vec![0; REPLACE];
    put(&mut block, 0, b"nat");
    put(&mut block, 32, &0b1_1011_u32.to_ne_bytes());
    put(
        &mut block,
        36,
        &u32::try_from(entries.len()).unwrap_or(0).to_ne_bytes(),
    );
    put(
        &mut block,
        40,
        &u32::try_from(table.len()).unwrap_or(0).to_ne_bytes(),
    );
    for (index, (first, policy)) in hook_entry.iter().zip(underflow).enumerate() {
        put(&mut block, 44 + 4 * index, &first.to_ne_bytes());
        put(&mut block, 64 + 4 * index, &policy.to_ne_bytes());
    }
    put(&mut block, NUM_COUNTERS, &FRESH_ENTRIES.to_ne_bytes());
    block.extend_from_slice(&table);
    block
}

/// Writes `bytes` into `block` at `at`.
fn put(block: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(place) = block.get_mut(at..at + bytes.len()) {
        place.copy_from_slice(bytes);
    }
}

/// The header of a match or a target, `struct xt_entry_match` and
/// `struct xt_entry_target`: its size, its name, and its revision 0.
fn extension(size: usize, name: &str) -> Vec<u8> {
    let mut header = vec![0; 32];
    put(
        &mut header,
        0,
        &u16::try_from(size).unwrap_or(0).to_ne_bytes(),
    );
    put(&mut header, 2, name.as_bytes());
    header
}

/// A verdict, `struct xt_standard_target`.
fn standard(verdict: i32) -> Vec<u8> {
    let mut target = extension(40, "");
    target.extend_from_slice(&verdict.to_ne_bytes());
    target.extend_from_slice(&[0; 4]);
    target
}

/// The table's end, `struct xt_error_target`.
fn error_target(name: &str) -> Vec<u8> {
    let mut target = extension(64, "ERROR");
    let mut text = [0; 32];
    put(&mut text, 0, name.as_bytes());
    target.extend_from_slice(&text);
    target
}

/// `REDIRECT` to `port`: one range, of protocol ports alone, from `port` to
/// `port`.
fn redirect(port: u16) -> Vec<u8> {
    let mut target = extension(56, "REDIRECT");
    let mut range = [0; 24];
    put(&mut range, 0, &1_u32.to_ne_bytes());
    put(&mut range, 4, &2_u32.to_ne_bytes());
    put(&mut range, 16, &port.to_be_bytes());
    put(&mut range, 18, &port.to_be_bytes());
    target.extend_from_slice(&range);
    target
}

/// The `udp` match for a destination port, `struct xt_udp`: any source
/// port, and `port` alone as the destination.
fn destination_port(port: u16) -> Vec<u8> {
    let mut found = extension(48, "udp");
    let mut ports = [0; 16];
    put(&mut ports, 2, &u16::MAX.to_ne_bytes());
    put(&mut ports, 4, &port.to_ne_bytes());
    put(&mut ports, 6, &port.to_ne_bytes());
    found.extend_from_slice(&ports);
    found
}

/// One `struct ipt_entry`, of `protocol`, with its matches and its target.
/// `not_loopback` is `! -d 127.0.0.0/8`.
fn entry(not_loopback: bool, protocol: u16, matches: &[u8], target: &[u8]) -> Vec<u8> {
    let mut entry = vec![0; ENTRY];
    if not_loopback {
        put(&mut entry, 4, &[127, 0, 0, 0]);
        put(&mut entry, 12, &[255, 0, 0, 0]);
        // The destination's match is inverted.
        put(&mut entry, 83, &[0x10]);
    }
    put(&mut entry, 80, &protocol.to_ne_bytes());
    let target_offset = ENTRY + matches.len();
    put(
        &mut entry,
        88,
        &u16::try_from(target_offset).unwrap_or(0).to_ne_bytes(),
    );
    put(
        &mut entry,
        90,
        &u16::try_from(target_offset + target.len())
            .unwrap_or(0)
            .to_ne_bytes(),
    );
    entry.extend_from_slice(matches);
    entry.extend_from_slice(target);
    entry
}
