//! The values the netwall works out from the host's state, its config, and
//! the node's records: the uplinks, `nodeaddrs`, `routed`, and `opened`. Each
//! is a plain function that makes no system call, so pamird at its start,
//! pamird as the host changes, and install all reach the same answer.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
};

use pamir_netlink_messages::kernel::RT_TABLE_MAIN;
use pamir_wire_format::name::{Namespace, PodName};

use crate::{BlockNumber, DeviceName, Opened, Prefix, Range, Uplinks, merge};

/// The device through which a pod's packets reach the host.
pub(crate) const PAMIR0: &str = "pamir0";

/// The main routing table's number. The pods' return rule looks the range up in
/// it.
pub(crate) const MAIN_TABLE: u32 = RT_TABLE_MAIN as u32;

/// The host's addresses, routes, and devices, as netlink reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostState {
    /// Every IPv4 address on every device.
    pub addresses: Vec<HostAddress>,
    /// Every unicast IPv4 route, and every IPv4 route that drops or refuses
    /// what it takes, in every routing table.
    pub routes: Vec<HostRoute>,
    /// Each device's name, by its index.
    pub devices: BTreeMap<u32, String>,
}

/// An IPv4 address on one of the host's devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostAddress {
    /// The device's index.
    pub device: u32,
    /// The host's own address.
    pub local: Ipv4Addr,
    /// The address that the prefix length covers: the host's own address,
    /// or the far end where the address has a peer.
    pub address: Ipv4Addr,
    /// The prefix length.
    pub length: u8,
}

/// An IPv4 route that the host holds: a unicast route, or one that drops or
/// refuses what it takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRoute {
    /// The routing table that holds it.
    pub table: u32,
    /// Where it leads.
    pub destination: Prefix,
    /// The index of each of its devices, several for a route of many
    /// paths.
    pub devices: Vec<u32>,
    /// The IPv4 gateways it and its paths name, in order.
    pub vias: Vec<Ipv4Addr>,
}

impl HostState {
    /// The names of `route`'s devices.
    fn names(&self, route: &HostRoute) -> BTreeSet<&str> {
        route
            .devices
            .iter()
            .filter_map(|index| self.devices.get(index).map(String::as_str))
            .collect()
    }

    /// Whether every device of `route` is named, and is one of `names`. A
    /// device whose name is not known is none of them.
    fn leaves_only_by(&self, route: &HostRoute, names: &BTreeSet<&str>) -> bool {
        !route.devices.is_empty()
            && route.devices.iter().all(|index| {
                self.devices
                    .get(index)
                    .is_some_and(|name| names.contains(name.as_str()))
            })
    }
}

/// The halves of the internet. Together they carry a default route as
/// OpenVPN takes it, each preferred to a default route for being longer.
fn halves() -> [Prefix; 2] {
    [
        Prefix::containing(Ipv4Addr::new(0, 0, 0, 0), 1),
        Prefix::containing(Ipv4Addr::new(128, 0, 0, 0), 1),
    ]
}

/// The uplinks: the devices named in pamird's settings, or else every
/// device by which a default route leaves, in any table. A device of a route of
/// many paths counts. A device that carries both halves of the internet
/// counts as one with a default route. Where each half leaves by a device
/// of its own, both count, since together they carry what a default route
/// would.
pub fn uplinks(setting: &Uplinks, host: &HostState) -> Vec<DeviceName> {
    if let Uplinks::Named(names) = setting {
        return names.clone();
    }
    default_route_devices(host)
        .into_iter()
        .filter_map(|name| name.parse().ok())
        .collect()
}

/// The devices of default routes whose names Pamir does not take for a
/// device's name, such as `tun+0`. Such a device is never an uplink, so pods
/// do not leave by it, and pamird and install report it whatever the
/// uplinks are, since the host's own way out leaves by it.
pub fn unusable_uplinks(host: &HostState) -> Vec<String> {
    default_route_devices(host)
        .into_iter()
        .filter(|name| name.parse::<DeviceName>().is_err())
        .map(str::to_owned)
        .collect()
}

/// The names of the devices of the default routes, as [`uplinks`] finds
/// them where the settings name none.
fn default_route_devices(host: &HostState) -> BTreeSet<&str> {
    let mut found: BTreeSet<&str> = BTreeSet::new();
    let [low, high] = halves();
    let mut low_devices = BTreeSet::new();
    let mut high_devices = BTreeSet::new();
    for route in &host.routes {
        let names = host.names(route);
        if route.destination.length() == 0 {
            found.extend(names);
        } else if route.destination == low {
            low_devices.extend(names);
        } else if route.destination == high {
            high_devices.extend(names);
        }
    }
    if !low_devices.is_empty() && !high_devices.is_empty() {
        let both: BTreeSet<&str> = low_devices.intersection(&high_devices).copied().collect();
        if both.is_empty() {
            found.extend(low_devices);
            found.extend(high_devices);
        } else {
            found.extend(both);
        }
    }
    found
}

/// `nodeaddrs`: every address the host holds, with the subnet of each. Each
/// address gives its own address, and the prefix of the address that its length
/// covers. For an address with a peer, that address is the far end's address. A
/// device given a lone address, with no subnet to read, also gives each IPv4
/// gateway through which its routes go, in any table: a cloud's gateway shows
/// only that way, by an on-link route or by the `onlink` flag. A gateway-less
/// route on such a device, such as a WireGuard tunnel's route, names no
/// neighbour and gives nothing. The list is merged.
pub fn nodeaddrs(host: &HostState) -> Vec<Prefix> {
    let mut found = Vec::new();
    let mut lone = BTreeSet::new();
    for address in &host.addresses {
        found.push(Prefix::address(address.local));
        found.push(Prefix::containing(address.address, address.length));
        if address.length == 32 && address.address == address.local {
            lone.insert(address.device);
        }
    }
    for route in &host.routes {
        if route.devices.iter().any(|device| lone.contains(device)) {
            found.extend(route.vias.iter().copied().map(Prefix::address));
        }
    }
    merge(found)
}

/// `routed`, and the routes inside the range it reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Routed {
    /// The destinations the host sends out of a device that is not an
    /// uplink, merged.
    pub prefixes: Vec<Prefix>,
    /// Each route of the main table inside the range that does not leave by
    /// `pamir0` alone, whatever its device. Being longer than the range's own
    /// route, it takes the host's replies to the pods whose addresses it
    /// covers, so pamird reports it. The pods' return rule looks the range up
    /// in the main table, so a route in another table takes none.
    pub inside_range: Vec<Prefix>,
}

/// `routed`: every route whose devices are not all uplinks, a route that
/// holds the range among them. It leaves out a default route, both halves of
/// the internet where both are there, a route by `pamir0` alone, and a route
/// inside the range. A route inside the range in the main table is reported.
/// The range's own addresses are in `nonpublic`, so a route that holds the
/// range changes nothing for them. A device whose name is not known is taken
/// for one that is no uplink, so that the set errs toward dropping.
pub fn routed(host: &HostState, uplinks: &[DeviceName], range: Range) -> Routed {
    let uplinks: BTreeSet<&str> = uplinks.iter().map(DeviceName::as_str).collect();
    let pamir0 = BTreeSet::from([PAMIR0]);
    let [low, high] = halves();
    let both_halves = [low, high]
        .iter()
        .all(|half| host.routes.iter().any(|route| route.destination == *half));
    let mut prefixes = Vec::new();
    let mut inside_range = BTreeSet::new();
    for route in &host.routes {
        let destination = route.destination;
        let a_half = destination == low || destination == high;
        if destination.length() == 0
            || (a_half && both_halves)
            || host.leaves_only_by(route, &pamir0)
        {
            continue;
        }
        if range.prefix().contains(destination) {
            if route.table == MAIN_TABLE {
                inside_range.insert(destination);
            }
            continue;
        }
        if !host.leaves_only_by(route, &uplinks) {
            prefixes.push(destination);
        }
    }
    Routed {
        prefixes: merge(prefixes),
        inside_range: inside_range.into_iter().collect(),
    }
}

/// An opening in Pamir's config: the pods it serves, and the destination and
/// TCP port it opens to them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    /// The pods the opening serves.
    pub serves: Serves,
    /// The address or prefix opened.
    pub destination: Prefix,
    /// The TCP port opened.
    pub port: u16,
}

/// The pods an opening serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Serves {
    /// One operator pod, by its namespace and id.
    OperatorPod {
        /// The pod's namespace.
        namespace: Namespace,
        /// The pod's id.
        pod: PodName,
    },
    /// Every `internet` pod of a namespace, its operator pods among them.
    Namespace(Namespace),
    /// Every `internet` pod on the node.
    Node,
}

/// A running `internet` pod, as the node's records hold it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningPod {
    /// The pod's namespace.
    pub namespace: Namespace,
    /// The pod's id.
    pub pod: PodName,
    /// Whether it is an operator pod.
    pub operator: bool,
    /// The pod's own address.
    pub address: Ipv4Addr,
}

/// A block that a namespace holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldBlock {
    /// The namespace that holds it.
    pub namespace: Namespace,
    /// The block.
    pub block: BlockNumber,
}

/// `opened`: each opening's entries by its form. An opening for one
/// operator pod gives an entry while that pod runs, from its address. An
/// opening for a namespace gives an entry for each block the namespace
/// holds. An opening for the node gives one entry, from the whole range.
pub fn opened(
    openings: &[Opening],
    pods: &[RunningPod],
    blocks: &[HeldBlock],
    range: Range,
) -> Vec<Opened> {
    let mut entries = Vec::new();
    for opening in openings {
        let mut entry = |source| {
            entries.push(Opened {
                source,
                destination: opening.destination,
                port: opening.port,
            });
        };
        match &opening.serves {
            Serves::OperatorPod { namespace, pod } => {
                for running in pods {
                    if running.operator && running.namespace == *namespace && running.pod == *pod {
                        entry(Prefix::address(running.address));
                    }
                }
            }
            Serves::Namespace(namespace) => {
                for held in blocks {
                    if held.namespace == *namespace {
                        entry(range.block(held.block));
                    }
                }
            }
            Serves::Node => entry(range.prefix()),
        }
    }
    entries.sort();
    entries.dedup();
    entries
}
