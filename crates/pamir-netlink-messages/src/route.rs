//! The route family's messages (`NETLINK_ROUTE`): devices, addresses,
//! routes, and rules, as requests to send and as answers and events to read.

use std::net::Ipv4Addr;

use crate::{
    Message, ReadError, Request, attributes,
    kernel::{
        AF_INET, AF_UNSPEC, FR_ACT_TO_TBL, FRA_DST, FRA_PAD, FRA_PRIORITY, FRA_PROTOCOL,
        FRA_SUPPRESS_PREFIXLEN, FRA_TABLE, IFA_ADDRESS, IFA_LOCAL, IFF_RUNNING, IFF_UP,
        IFLA_IFNAME, IFLA_INFO_DATA, IFLA_INFO_KIND, IFLA_LINK, IFLA_LINKINFO, IFLA_NET_NS_FD,
        NLM_F_ACK, NLM_F_CREATE, NLM_F_DUMP, NLM_F_EXCL, NLM_F_REPLACE, NLM_F_REQUEST,
        RT_SCOPE_LINK, RT_SCOPE_UNIVERSE, RT_TABLE_MAIN, RTA_DST, RTA_GATEWAY, RTA_MULTIPATH,
        RTA_OIF, RTA_PREFSRC, RTA_TABLE, RTM_DELADDR, RTM_DELLINK, RTM_DELROUTE, RTM_DELRULE,
        RTM_F_CLONED, RTM_GETADDR, RTM_GETLINK, RTM_GETROUTE, RTM_GETRULE, RTM_NEWADDR,
        RTM_NEWLINK, RTM_NEWROUTE, RTM_NEWRULE, RTN_UNICAST, RTPROT_STATIC, VETH_INFO_PEER,
    },
    message::aligned,
};

/// The bytes of a device's own header (`struct ifinfomsg`).
const LINK_HEADER: usize = 16;
/// The bytes of an address's own header (`struct ifaddrmsg`).
const ADDRESS_HEADER: usize = 8;
/// The bytes of a route's own header (`struct rtmsg`). A rule's header
/// (`struct fib_rule_hdr`) has the same shape.
const ROUTE_HEADER: usize = 12;
/// The bytes of one path of a route of many (`struct rtnexthop`).
const NEXTHOP_HEADER: usize = 8;

/// A device's own header: its family, its type, its index, and its flags
/// with the mask of those to change.
fn link_header(index: u32, flags: u32, change: u32) -> [u8; LINK_HEADER] {
    let mut header = [0; LINK_HEADER];
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    header[8..12].copy_from_slice(&flags.to_ne_bytes());
    header[12..16].copy_from_slice(&change.to_ne_bytes());
    header
}

/// An address's own header.
fn address_header(length: u8, scope: u8, device: u32) -> [u8; ADDRESS_HEADER] {
    let mut header = [0; ADDRESS_HEADER];
    header[0] = AF_INET;
    header[1] = length;
    header[3] = scope;
    header[4..8].copy_from_slice(&device.to_ne_bytes());
    header
}

/// A route's own header, and a rule's header: the family, the destination's
/// length, the table where it is below 256, the protocol, the scope, and the
/// type or the action.
fn route_header(length: u8, table: u8, protocol: u8, scope: u8, kind: u8) -> [u8; ROUTE_HEADER] {
    [
        AF_INET, length, 0, 0, table, protocol, scope, kind, 0, 0, 0, 0,
    ]
}

/// Asks for every device.
pub fn dump_links() -> Request {
    Request::new(
        RTM_GETLINK,
        NLM_F_REQUEST | NLM_F_DUMP,
        &link_header(0, 0, 0),
    )
}

/// Asks for one device by its name.
pub fn get_link(name: &str) -> Request {
    let mut request = Request::new(RTM_GETLINK, NLM_F_REQUEST, &link_header(0, 0, 0));
    request.attribute_text(IFLA_IFNAME, name);
    request
}

/// Makes a veth named `name` here, whose other end, `peer`, is made in the
/// network namespace of the descriptor `namespace`. Both are down.
pub fn new_veth(name: &str, peer: &str, namespace: u32) -> Request {
    let mut request = Request::new(
        RTM_NEWLINK,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
        &link_header(0, 0, 0),
    );
    request.attribute_text(IFLA_IFNAME, name);
    request.begin_nested(IFLA_LINKINFO);
    request.attribute_text(IFLA_INFO_KIND, "veth");
    request.begin_nested(IFLA_INFO_DATA);
    request.begin_nested(VETH_INFO_PEER);
    request.raw(&link_header(0, 0, 0));
    request.attribute_text(IFLA_IFNAME, peer);
    request.attribute_u32(IFLA_NET_NS_FD, namespace);
    request.end_nested();
    request.end_nested();
    request.end_nested();
    request
}

/// Sets the device numbered `index` up.
pub fn set_up(index: u32) -> Request {
    Request::new(
        RTM_NEWLINK,
        NLM_F_REQUEST | NLM_F_ACK,
        &link_header(index, IFF_UP, IFF_UP),
    )
}

/// Removes the device numbered `index`. Removing one end of a veth removes
/// both.
pub fn delete_link(index: u32) -> Request {
    Request::new(
        RTM_DELLINK,
        NLM_F_REQUEST | NLM_F_ACK,
        &link_header(index, 0, 0),
    )
}

/// Asks for every IPv4 address.
pub fn dump_addresses() -> Request {
    Request::new(
        RTM_GETADDR,
        NLM_F_REQUEST | NLM_F_DUMP,
        &address_header(0, 0, 0),
    )
}

/// Adds `local` with `length` to the device numbered `device`, or leaves it
/// where it is already. A `peer` is the far end, and the length applies to it.
pub fn new_address(device: u32, local: Ipv4Addr, length: u8, peer: Option<Ipv4Addr>) -> Request {
    let mut request = Request::new(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
        &address_header(length, RT_SCOPE_UNIVERSE, device),
    );
    request.attribute(IFA_LOCAL, &local.octets());
    request.attribute(IFA_ADDRESS, &peer.unwrap_or(local).octets());
    request
}

/// Removes `local` with `length` from the device numbered `device`.
/// `address` is the address the length covers: `local` itself, or the peer
/// where the address has one. The kernel matches the address on its peer,
/// and checks the length only where the request names the peer, so a
/// request without one would remove the first address with `local`
/// whatever its length.
pub fn delete_address(device: u32, local: Ipv4Addr, address: Ipv4Addr, length: u8) -> Request {
    let mut request = Request::new(
        RTM_DELADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        &address_header(length, RT_SCOPE_UNIVERSE, device),
    );
    request.attribute(IFA_LOCAL, &local.octets());
    request.attribute(IFA_ADDRESS, &address.octets());
    request
}

/// Asks for every IPv4 route, in every table.
pub fn dump_routes() -> Request {
    Request::new(
        RTM_GETROUTE,
        NLM_F_REQUEST | NLM_F_DUMP,
        &route_header(0, 0, 0, 0, 0),
    )
}

/// A route that pamird adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewRoute {
    /// Where it leads.
    pub destination: Ipv4Addr,
    /// The destination's prefix length.
    pub length: u8,
    /// The gateway.
    pub gateway: Ipv4Addr,
    /// Its output device.
    pub device: u32,
    /// The source address it gives what the host sends by it.
    pub source: Option<Ipv4Addr>,
}

impl NewRoute {
    /// The route's own header and attributes, in the main table.
    fn request(&self, kind: u16, flags: u16) -> Request {
        let mut request = Request::new(
            kind,
            flags,
            &route_header(
                self.length,
                RT_TABLE_MAIN,
                RTPROT_STATIC,
                RT_SCOPE_UNIVERSE,
                RTN_UNICAST,
            ),
        );
        request.attribute(RTA_DST, &self.destination.octets());
        request.attribute(RTA_GATEWAY, &self.gateway.octets());
        request.attribute_u32(RTA_OIF, self.device);
        if let Some(source) = self.source {
            request.attribute(RTA_PREFSRC, &source.octets());
        }
        request
    }
}

/// Adds `route` to the main table, or replaces the route whose place it
/// would take.
pub fn new_route(route: &NewRoute) -> Request {
    route.request(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
    )
}

/// Removes `route` from the main table.
pub fn delete_route(route: &NewRoute) -> Request {
    route.request(RTM_DELROUTE, NLM_F_REQUEST | NLM_F_ACK)
}

/// A route by its output device alone, with no gateway, such as a pod's
/// default route through loopback, where netshim takes its connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceRoute {
    /// Where it leads. gVisor's release 20261005.0 refused a default route
    /// with no destination, so the message names it even then.
    pub destination: Ipv4Addr,
    /// The destination's prefix length.
    pub length: u8,
    /// Its output device.
    pub device: u32,
    /// The source address it gives what is sent by it. The kernel needs one
    /// on a default route through loopback, and gVisor refuses one there.
    pub source: Option<Ipv4Addr>,
}

/// Adds `route` to the main table, or replaces the route whose place it
/// would take.
pub fn new_device_route(route: &DeviceRoute) -> Request {
    let mut request = Request::new(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE,
        &route_header(
            route.length,
            RT_TABLE_MAIN,
            RTPROT_STATIC,
            RT_SCOPE_LINK,
            RTN_UNICAST,
        ),
    );
    request.attribute(RTA_DST, &route.destination.octets());
    request.attribute_u32(RTA_OIF, route.device);
    if let Some(source) = route.source {
        request.attribute(RTA_PREFSRC, &source.octets());
    }
    request
}

/// Asks for every IPv4 rule.
pub fn dump_rules() -> Request {
    Request::new(
        RTM_GETRULE,
        NLM_F_REQUEST | NLM_F_DUMP,
        &route_header(0, 0, 0, 0, 0),
    )
}

/// The protocol number that marks the pods' return rule as pamird's own. No
/// program in the kernel's list of protocol numbers, or in iproute2's list,
/// uses it. A request that names it matches only rules that carry it, so a
/// delete never removes another program's rule that looks the same.
pub const PAMIR_PROTOCOL: u8 = 147;

/// The rule that looks what is sent to `destination` up in the main table,
/// at `priority`, marked with [`PAMIR_PROTOCOL`].
fn main_rule(kind: u16, flags: u16, destination: Ipv4Addr, length: u8, priority: u32) -> Request {
    let mut request = Request::new(
        kind,
        flags,
        &route_header(length, RT_TABLE_MAIN, 0, 0, FR_ACT_TO_TBL),
    );
    request.attribute(FRA_DST, &destination.octets());
    request.attribute_u32(FRA_PRIORITY, priority);
    request.attribute(FRA_PROTOCOL, &[PAMIR_PROTOCOL]);
    request
}

/// Adds the rule that looks what is sent to `destination` up in the main
/// table, at `priority`.
pub fn new_rule(destination: Ipv4Addr, length: u8, priority: u32) -> Request {
    main_rule(
        RTM_NEWRULE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
        destination,
        length,
        priority,
    )
}

/// Removes that rule, and no rule of another protocol.
pub fn delete_rule(destination: Ipv4Addr, length: u8, priority: u32) -> Request {
    main_rule(
        RTM_DELRULE,
        NLM_F_REQUEST | NLM_F_ACK,
        destination,
        length,
        priority,
    )
}

/// A device, as an answer or an event names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The device's index.
    pub index: u32,
    /// Its name.
    pub name: String,
    /// Whether it is up.
    pub up: bool,
    /// Whether it is running: up, with its carrier, and with its queue
    /// ready. A veth drops what it is given before then.
    pub running: bool,
    /// Its kind, such as `veth`, where it has one.
    pub kind: Option<String>,
    /// The index of its peer, for a veth, in the peer's namespace.
    pub peer: Option<u32>,
}

impl Link {
    /// Reads a device from a message of `RTM_NEWLINK` or `RTM_DELLINK`. A
    /// message of another kind is none, and so is one of another family. A
    /// bridge sends a message of its own family about one of its ports, and
    /// sends it as `RTM_DELLINK` when the port leaves the bridge and the
    /// device stays.
    pub fn read(message: &Message<'_>) -> Result<Option<Link>, ReadError> {
        if message.kind != RTM_NEWLINK && message.kind != RTM_DELLINK {
            return Ok(None);
        }
        let header = message
            .body
            .get(..LINK_HEADER)
            .ok_or(ReadError::Short("a device's header"))?;
        if header[0] != AF_UNSPEC {
            return Ok(None);
        }
        let index = u32::from_ne_bytes([header[4], header[5], header[6], header[7]]);
        let flags = u32::from_ne_bytes([header[8], header[9], header[10], header[11]]);
        let mut link = Link {
            index,
            name: String::new(),
            up: flags & IFF_UP != 0,
            running: flags & IFF_RUNNING != 0,
            kind: None,
            peer: None,
        };
        for attribute in attributes(&message.body[LINK_HEADER..]) {
            let attribute = attribute?;
            match attribute.kind {
                IFLA_IFNAME => link.name = attribute.text().into_owned(),
                IFLA_LINK => link.peer = Some(attribute.u32()?),
                IFLA_LINKINFO => {
                    for info in attributes(attribute.value) {
                        let info = info?;
                        if info.kind == IFLA_INFO_KIND {
                            link.kind = Some(info.text().into_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(Some(link))
    }
}

/// An IPv4 address, as an answer or an event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    /// The device's index.
    pub device: u32,
    /// The prefix length.
    pub length: u8,
    /// The host's own address.
    pub local: Ipv4Addr,
    /// The address that the length covers: the far end's address, where it
    /// has a peer.
    pub address: Ipv4Addr,
}

impl Address {
    /// Reads an address from a message of `RTM_NEWADDR` or `RTM_DELADDR`. A
    /// message of another kind is none, and so is an address of another
    /// family.
    pub fn read(message: &Message<'_>) -> Result<Option<Address>, ReadError> {
        if message.kind != RTM_NEWADDR && message.kind != RTM_DELADDR {
            return Ok(None);
        }
        let header = message
            .body
            .get(..ADDRESS_HEADER)
            .ok_or(ReadError::Short("an address's header"))?;
        if header[0] != AF_INET {
            return Ok(None);
        }
        let mut local = None;
        let mut address = None;
        for attribute in attributes(&message.body[ADDRESS_HEADER..]) {
            let attribute = attribute?;
            match attribute.kind {
                IFA_LOCAL => local = Some(ipv4(attribute.value)?),
                IFA_ADDRESS => address = Some(ipv4(attribute.value)?),
                _ => {}
            }
        }
        let Some(address) = address.or(local) else {
            return Err(ReadError::Short("an address"));
        };
        Ok(Some(Address {
            device: u32::from_ne_bytes([header[4], header[5], header[6], header[7]]),
            length: header[1],
            local: local.unwrap_or(address),
            address,
        }))
    }
}

/// An IPv4 route, as an answer or an event names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Its table.
    pub table: u32,
    /// Where it leads.
    pub destination: Ipv4Addr,
    /// The destination's prefix length.
    pub length: u8,
    /// Its type: `RTN_UNICAST` for a route to a destination elsewhere.
    pub kind: u8,
    /// The index of each of its devices. A route over a nexthop object
    /// names its devices only while the kernel's `nexthop_compat_mode` is
    /// on, as it is unless an administrator turned it off.
    pub devices: Vec<u32>,
    /// The IPv4 gateways it and its paths name, in order. A gateway of
    /// another family, as `RTA_VIA` names one, is not among them.
    pub vias: Vec<Ipv4Addr>,
}

impl Route {
    /// Reads a route from a message of `RTM_NEWROUTE` or `RTM_DELROUTE`. A
    /// message of another kind is none, and so is a route of another family.
    /// A cached exception to a route is none too. A dump holds each beside
    /// the routes.
    pub fn read(message: &Message<'_>) -> Result<Option<Route>, ReadError> {
        if message.kind != RTM_NEWROUTE && message.kind != RTM_DELROUTE {
            return Ok(None);
        }
        let header = message
            .body
            .get(..ROUTE_HEADER)
            .ok_or(ReadError::Short("a route's header"))?;
        let flags = u32::from_ne_bytes([header[8], header[9], header[10], header[11]]);
        if header[0] != AF_INET || flags & RTM_F_CLONED != 0 {
            return Ok(None);
        }
        let mut route = Route {
            table: u32::from(header[4]),
            destination: Ipv4Addr::UNSPECIFIED,
            length: header[1],
            kind: header[7],
            devices: Vec::new(),
            vias: Vec::new(),
        };
        for attribute in attributes(&message.body[ROUTE_HEADER..]) {
            let attribute = attribute?;
            match attribute.kind {
                RTA_DST => route.destination = ipv4(attribute.value)?,
                RTA_TABLE => route.table = attribute.u32()?,
                RTA_OIF => route.devices.push(attribute.u32()?),
                RTA_GATEWAY => route.vias.push(ipv4(attribute.value)?),
                RTA_MULTIPATH => route.read_paths(attribute.value)?,
                _ => {}
            }
        }
        Ok(Some(route))
    }

    /// Reads a route's paths: each a header with its device, followed by
    /// its own attributes.
    fn read_paths(&mut self, mut bytes: &[u8]) -> Result<(), ReadError> {
        while !bytes.is_empty() {
            let header = bytes
                .get(..NEXTHOP_HEADER)
                .ok_or(ReadError::Short("a path's header"))?;
            let length = usize::from(u16::from_ne_bytes([header[0], header[1]]));
            if length < NEXTHOP_HEADER || length > bytes.len() {
                return Err(ReadError::Length("a path"));
            }
            self.devices.push(u32::from_ne_bytes([
                header[4], header[5], header[6], header[7],
            ]));
            for attribute in attributes(&bytes[NEXTHOP_HEADER..length]) {
                let attribute = attribute?;
                if attribute.kind == RTA_GATEWAY {
                    self.vias.push(ipv4(attribute.value)?);
                }
            }
            bytes = bytes.get(aligned(length)..).unwrap_or(&[]);
        }
        Ok(())
    }
}

/// An IPv4 rule, as an answer or an event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Its priority.
    pub priority: u32,
    /// Its destination and the destination's prefix length, where it has
    /// one.
    pub destination: Option<(Ipv4Addr, u8)>,
    /// The table where it looks a destination up.
    pub table: u32,
    /// Whether it does nothing but look its destination up in its table. A
    /// rule that matches on anything else, inverts its match, refuses some
    /// answers, or takes another action is not plain, and is not pamird's
    /// rule, whatever its priority and table.
    pub plain: bool,
    /// The protocol number of the program that added it.
    pub protocol: u8,
}

impl Rule {
    /// Reads a rule from a message of `RTM_NEWRULE` or `RTM_DELRULE`. A
    /// message of another kind is none, and so is a rule of another family.
    /// The rule's header holds the source's length, the type of service, the
    /// action, and the flags, among them the flag that inverts the match. A
    /// rule is plain only where all four do nothing but look its
    /// destination up.
    pub fn read(message: &Message<'_>) -> Result<Option<Rule>, ReadError> {
        if message.kind != RTM_NEWRULE && message.kind != RTM_DELRULE {
            return Ok(None);
        }
        let header = message
            .body
            .get(..ROUTE_HEADER)
            .ok_or(ReadError::Short("a rule's header"))?;
        if header[0] != AF_INET {
            return Ok(None);
        }
        let flags = u32::from_ne_bytes([header[8], header[9], header[10], header[11]]);
        let mut rule = Rule {
            priority: 0,
            destination: None,
            table: u32::from(header[4]),
            plain: header[2] == 0 && header[3] == 0 && header[7] == FR_ACT_TO_TBL && flags == 0,
            protocol: 0,
        };
        for attribute in attributes(&message.body[ROUTE_HEADER..]) {
            let attribute = attribute?;
            match attribute.kind {
                FRA_DST => rule.destination = Some((ipv4(attribute.value)?, header[1])),
                FRA_PRIORITY => rule.priority = attribute.u32()?,
                FRA_TABLE => rule.table = attribute.u32()?,
                FRA_SUPPRESS_PREFIXLEN => rule.plain &= attribute.u32()? == u32::MAX,
                FRA_PROTOCOL => {
                    rule.protocol = *attribute
                        .value
                        .first()
                        .ok_or(ReadError::Size("a rule's protocol"))?;
                }
                FRA_PAD => {}
                _ => rule.plain = false,
            }
        }
        Ok(Some(rule))
    }
}

/// Reads an IPv4 address from an attribute's value.
fn ipv4(value: &[u8]) -> Result<Ipv4Addr, ReadError> {
    let octets: [u8; 4] = value
        .try_into()
        .map_err(|_| ReadError::Size("an IPv4 address"))?;
    Ok(Ipv4Addr::from(octets))
}
