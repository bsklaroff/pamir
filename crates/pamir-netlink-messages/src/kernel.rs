//! The kernel's numbers that the messages use, named as the kernel names
//! them. Nearly all come from the kernel's headers for programs, such as
//! `linux/netlink.h`, `linux/rtnetlink.h`, `linux/if_link.h`,
//! `linux/fib_rules.h`, and `linux/netfilter/nfnetlink_conntrack.h`. The
//! kernel never changes a number of its interface to programs.

/// The address family of IPv4.
pub const AF_INET: u8 = 2;
/// No family: a device's own messages carry it.
pub const AF_UNSPEC: u8 = 0;

/// A message that carries an error, or with an error of zero an
/// acknowledgment.
pub const NLMSG_ERROR: u16 = 2;
/// The message that ends a dump.
pub const NLMSG_DONE: u16 = 3;

/// A request. Every message to the kernel is one.
pub const NLM_F_REQUEST: u16 = 0x1;
/// One of several messages of an answer.
pub const NLM_F_MULTI: u16 = 0x2;
/// Asks for an acknowledgment.
pub const NLM_F_ACK: u16 = 0x4;
/// The dump was interrupted by a change, and must be asked for again.
pub const NLM_F_DUMP_INTR: u16 = 0x10;
/// Asks for every object of the kind.
pub const NLM_F_DUMP: u16 = 0x300;
/// Replaces an object that exists.
pub const NLM_F_REPLACE: u16 = 0x100;
/// Refuses to touch an object that exists.
pub const NLM_F_EXCL: u16 = 0x200;
/// Makes an object that does not exist.
pub const NLM_F_CREATE: u16 = 0x400;

/// An attribute that holds attributes.
pub const NLA_F_NESTED: u16 = 0x8000;
/// An attribute whose value is in network byte order.
pub const NLA_F_NET_BYTEORDER: u16 = 0x4000;
/// The bits of an attribute's type that name it.
pub const NLA_TYPE_MASK: u16 = !(NLA_F_NESTED | NLA_F_NET_BYTEORDER);

/// Makes a device.
pub const RTM_NEWLINK: u16 = 16;
/// Removes a device.
pub const RTM_DELLINK: u16 = 17;
/// Asks for a device, or for every device.
pub const RTM_GETLINK: u16 = 18;
/// Adds an address.
pub const RTM_NEWADDR: u16 = 20;
/// Removes an address.
pub const RTM_DELADDR: u16 = 21;
/// Asks for every address.
pub const RTM_GETADDR: u16 = 22;
/// Adds a route.
pub const RTM_NEWROUTE: u16 = 24;
/// Removes a route.
pub const RTM_DELROUTE: u16 = 25;
/// Asks for every route.
pub const RTM_GETROUTE: u16 = 26;
/// Adds a rule.
pub const RTM_NEWRULE: u16 = 32;
/// Removes a rule.
pub const RTM_DELRULE: u16 = 33;
/// Asks for every rule.
pub const RTM_GETRULE: u16 = 34;

/// The group of events for devices.
pub const RTMGRP_LINK: u32 = 0x1;
/// The group of events for IPv4 addresses.
pub const RTMGRP_IPV4_IFADDR: u32 = 0x10;

/// A device that is up.
pub const IFF_UP: u32 = 0x1;
/// A device that is up and has its carrier, with its queue ready for
/// packets.
pub const IFF_RUNNING: u32 = 0x40;

/// A device's name.
pub const IFLA_IFNAME: u16 = 3;
/// The index of a device's peer, for a veth.
pub const IFLA_LINK: u16 = 5;
/// The device's kind, and the kind's own attributes.
pub const IFLA_LINKINFO: u16 = 18;
/// The descriptor of the network namespace that is to hold a new device.
pub const IFLA_NET_NS_FD: u16 = 28;
/// The kind's name, inside `IFLA_LINKINFO`.
pub const IFLA_INFO_KIND: u16 = 1;
/// The kind's own attributes, inside `IFLA_LINKINFO`.
pub const IFLA_INFO_DATA: u16 = 2;
/// A veth's other end, inside `IFLA_INFO_DATA`.
pub const VETH_INFO_PEER: u16 = 1;

/// The address that the prefix covers: the far end's address, for an
/// address with a peer.
pub const IFA_ADDRESS: u16 = 1;
/// The host's own address.
pub const IFA_LOCAL: u16 = 2;

/// A route's destination.
pub const RTA_DST: u16 = 1;
/// A route's output device.
pub const RTA_OIF: u16 = 4;
/// A route's gateway.
pub const RTA_GATEWAY: u16 = 5;
/// The source address a route gives what the host sends by it.
pub const RTA_PREFSRC: u16 = 7;
/// A route's paths, for a route of many.
pub const RTA_MULTIPATH: u16 = 9;
/// A route's table, where the number is past 255.
pub const RTA_TABLE: u16 = 15;
/// A route's gateway, of any family.
pub const RTA_VIA: u16 = 18;

/// The main routing table.
pub const RT_TABLE_MAIN: u8 = 254;
/// The flag of a route's message that marks a cached exception: a path's
/// MTU that an ICMP message taught, or a redirect. A dump of routes holds
/// each beside the routes, and no event tells of one.
pub const RTM_F_CLONED: u32 = 0x200;
/// A route to a destination elsewhere.
pub const RTN_UNICAST: u8 = 1;
/// A route whose packets are dropped.
pub const RTN_BLACKHOLE: u8 = 6;
/// A route whose packets are refused as unreachable.
pub const RTN_UNREACHABLE: u8 = 7;
/// A route whose packets are refused as prohibited.
pub const RTN_PROHIBIT: u8 = 8;
/// A route that ends the lookup in its table, so that the next rule answers.
pub const RTN_THROW: u8 = 9;
/// A route's scope: anywhere.
pub const RT_SCOPE_UNIVERSE: u8 = 0;
/// A route's scope: the device's own link, for a route with no gateway.
pub const RT_SCOPE_LINK: u8 = 253;
/// A route added by an administrator. The kernel does not interpret the
/// number.
pub const RTPROT_STATIC: u8 = 4;

/// A rule's destination.
pub const FRA_DST: u16 = 1;
/// A rule's priority.
pub const FRA_PRIORITY: u16 = 6;
/// The longest prefix a rule's answer may have and still be refused, or
/// `u32::MAX` for none.
pub const FRA_SUPPRESS_PREFIXLEN: u16 = 14;
/// A rule's table, where the number is past 255.
pub const FRA_TABLE: u16 = 15;
/// Padding that aligns the next attribute.
pub const FRA_PAD: u16 = 18;
/// The kind of program that added a rule.
pub const FRA_PROTOCOL: u16 = 21;
/// A rule that looks a destination up in a table.
pub const FR_ACT_TO_TBL: u8 = 1;

/// The subsystem of nftables' messages (`linux/netfilter/nfnetlink.h`). A
/// message's type is the subsystem shifted left by eight, and its own
/// number.
pub const NFNL_SUBSYS_NFTABLES: u16 = 10;
/// The number of the group of nftables' events. A socket's bind mask, unlike
/// the `RTMGRP_*` masks, holds it as the bit `1 << (NFNLGRP_NFTABLES - 1)`.
pub const NFNLGRP_NFTABLES: u32 = 7;
/// The message that ends each transaction, holding the ruleset's new
/// generation (`linux/netfilter/nf_tables.h`).
pub const NFT_MSG_NEWGEN: u16 = 15;
/// Asks for the ruleset's generation.
pub const NFT_MSG_GETGEN: u16 = 16;
/// The family of a table of both IPv4 and IPv6.
pub const NFPROTO_INET: u8 = 1;
/// The family of a table of IPv4 alone.
pub const NFPROTO_IPV4: u8 = 2;
/// The attribute that holds a table's name, in a table's message. Every
/// object's message names its table with the same number:
/// `NFTA_CHAIN_TABLE`, `NFTA_SET_TABLE`, and the rest.
pub const NFTA_TABLE_NAME: u16 = 1;
/// The generation, in network byte order (`NFTA_GEN_ID`).
pub const NFTA_GEN_ID: u16 = 1;
/// The number of the process that committed or asked
/// (`NFTA_GEN_PROC_PID`).
pub const NFTA_GEN_PROC_PID: u16 = 2;
/// The name of the process that committed or asked (`NFTA_GEN_PROC_NAME`).
pub const NFTA_GEN_PROC_NAME: u16 = 3;

/// The subsystem of connection tracking's messages
/// (`linux/netfilter/nfnetlink.h`).
pub const NFNL_SUBSYS_CTNETLINK: u16 = 1;
/// A connection's record, as a listing gives it
/// (`linux/netfilter/nfnetlink_conntrack.h`).
pub const IPCTNL_MSG_CT_NEW: u16 = 0;
/// Asks for connections' records.
pub const IPCTNL_MSG_CT_GET: u16 = 1;
/// Deletes a connection's record.
pub const IPCTNL_MSG_CT_DELETE: u16 = 2;
/// A record's original direction: who opened the connection, to whom.
pub const CTA_TUPLE_ORIG: u16 = 1;
/// A record's id, in network byte order.
pub const CTA_ID: u16 = 12;
/// A listing's filter, from Linux 5.8.
pub const CTA_FILTER: u16 = 25;
/// The addresses of a direction, inside `CTA_TUPLE_ORIG`.
pub const CTA_TUPLE_IP: u16 = 1;
/// The protocol and ports of a direction, inside `CTA_TUPLE_ORIG`.
pub const CTA_TUPLE_PROTO: u16 = 2;
/// The source address, inside `CTA_TUPLE_IP`.
pub const CTA_IP_V4_SRC: u16 = 1;
/// The destination address, inside `CTA_TUPLE_IP`.
pub const CTA_IP_V4_DST: u16 = 2;
/// The protocol's number, inside `CTA_TUPLE_PROTO`.
pub const CTA_PROTO_NUM: u16 = 1;
/// The source port, inside `CTA_TUPLE_PROTO`, in network byte order.
pub const CTA_PROTO_SRC_PORT: u16 = 2;
/// The destination port, inside `CTA_TUPLE_PROTO`, in network byte order.
pub const CTA_PROTO_DST_PORT: u16 = 3;
/// The fields of the original direction that the filter matches.
pub const CTA_FILTER_ORIG_FLAGS: u16 = 1;
/// The fields of the reply direction that the filter matches.
pub const CTA_FILTER_REPLY_FLAGS: u16 = 2;
/// A record's zone, in network byte order.
pub const CTA_ZONE: u16 = 18;
/// The filter matches the original direction's source address. The kernel
/// defines it in `net/netfilter/nf_internals.h`, a header of its own and
/// not one for programs.
pub const CTA_FILTER_F_CTA_IP_SRC: u32 = 1;
