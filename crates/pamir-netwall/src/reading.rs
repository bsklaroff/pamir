//! Reading the host's addresses, routes, rules, and devices whole, over
//! netlink: by pamird after each change the host reports, and by install.

use std::collections::{BTreeMap, BTreeSet};

use pamir_netlink_messages::{
    kernel::{RTN_BLACKHOLE, RTN_PROHIBIT, RTN_THROW, RTN_UNICAST, RTN_UNREACHABLE},
    route::{Address, Link, Route, Rule, dump_addresses, dump_links, dump_routes, dump_rules},
};

use crate::{
    Device, HostAddress, HostListing, HostRoute, HostRule, HostState, NetlinkError, Prefix, Socket,
    values::MAIN_TABLE,
};

/// Reads everything the host's reconciler holds, on a socket that asks.
pub fn read_host(socket: &mut Socket) -> Result<HostListing, NetlinkError> {
    let mut state = HostState {
        addresses: Vec::new(),
        routes: Vec::new(),
        devices: BTreeMap::new(),
    };
    let mut down = BTreeSet::new();
    for message in socket.dump(&dump_links())? {
        let Some(link) = Link::read(&message.message())? else {
            continue;
        };
        if !link.up {
            down.insert(link.index);
        }
        state.devices.insert(link.index, link.name);
    }
    for message in socket.dump(&dump_addresses())? {
        if let Some(address) = Address::read(&message.message())? {
            state.addresses.push(host_address(&address));
        }
    }
    for message in socket.dump(&dump_routes())? {
        if let Some(route) = Route::read(&message.message())?
            && let Some(route) = host_route(&route)
        {
            state.routes.push(route);
        }
    }
    let mut rules = Vec::new();
    for message in socket.dump(&dump_rules())? {
        if let Some(rule) = Rule::read(&message.message())? {
            rules.push(host_rule(&rule));
        }
    }
    Ok(HostListing { state, rules, down })
}

/// A device's facts as install reads them, where it is there.
pub fn read_device(socket: &mut Socket, name: &str) -> Result<Option<Device>, NetlinkError> {
    let mut found = None;
    for message in socket.dump(&dump_links())? {
        let Some(link) = Link::read(&message.message())? else {
            continue;
        };
        if link.name == name {
            found = Some(Device {
                index: link.index,
                veth: link.kind.as_deref() == Some("veth"),
                peer: link.peer,
            });
        }
    }
    Ok(found)
}

/// The number of pods' veths among the devices.
pub fn count_pod_veths(socket: &mut Socket) -> Result<usize, NetlinkError> {
    let mut count = 0;
    for message in socket.dump(&dump_links())? {
        if let Some(link) = Link::read(&message.message())?
            && pod_veth(&link)
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Whether `link` is a pod's veth: a veth named `pmr` and twelve hex
/// digits.
pub fn pod_veth(link: &Link) -> bool {
    let hex = link
        .name
        .strip_prefix("pmr")
        .is_some_and(|rest| rest.len() == 12 && rest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    hex && link.kind.as_deref() == Some("veth")
}

/// An address as the reconciler holds it.
pub fn host_address(address: &Address) -> HostAddress {
    HostAddress {
        device: address.device,
        local: address.local,
        address: address.address,
        length: address.length,
    }
}

/// A route as the reconciler holds it, if it is a unicast route, or a route
/// that drops or refuses what it takes: a blackhole, unreachable, or
/// prohibit route. Such a route has no device, takes the place of a route
/// with the same identity, and takes a range as any route does. A throw
/// route of the main table counts as such a route too. It ends the lookup
/// of the pods' return rule, so the next rule takes the pods' replies. A
/// throw route of another table hands its destinations on to the tables
/// after it, and carries nothing by itself. A route of another type, a local
/// or a broadcast one, carries nothing out of the host.
pub fn host_route(route: &Route) -> Option<HostRoute> {
    match route.kind {
        RTN_UNICAST | RTN_BLACKHOLE | RTN_UNREACHABLE | RTN_PROHIBIT => {}
        RTN_THROW if route.table == MAIN_TABLE => {}
        _ => return None,
    }
    Some(HostRoute {
        table: route.table,
        destination: Prefix::containing(route.destination, route.length),
        devices: route.devices.clone(),
        vias: route.vias.clone(),
    })
}

/// A rule as the reconciler holds it.
pub fn host_rule(rule: &Rule) -> HostRule {
    HostRule {
        priority: rule.priority,
        destination: rule
            .destination
            .map(|(network, length)| Prefix::containing(network, length)),
        table: rule.table,
        plain: rule.plain,
        protocol: rule.protocol,
    }
}
