//! The two nftables tables, each rendered whole as the text `nft -f` loads:
//! the netwall's table, in the netwall's namespace, and the host's table.

use std::{collections::BTreeMap, fmt::Write, net::Ipv4Addr};

use crate::{DeviceName, Prefix, Range, merge};

/// The non-public destinations a pod never reaches but through an opening:
/// every special-purpose block that is no one's to reach, multicast and the
/// reserved space, and each known address where a cloud serves credentials.
/// No prefix is to be added to it. `denied` holds what only the operator
/// knows, and `nodeaddrs` and `routed` hold what only the host knows.
pub const NON_PUBLIC: [Prefix; 15] = [
    Prefix::constant([0, 0, 0, 0], 8),
    Prefix::constant([10, 0, 0, 0], 8),
    Prefix::constant([100, 64, 0, 0], 10),
    Prefix::constant([127, 0, 0, 0], 8),
    Prefix::constant([169, 254, 0, 0], 16),
    Prefix::constant([172, 16, 0, 0], 12),
    Prefix::constant([192, 0, 0, 0], 24),
    Prefix::constant([192, 0, 2, 0], 24),
    Prefix::constant([192, 88, 99, 0], 24),
    Prefix::constant([192, 168, 0, 0], 16),
    Prefix::constant([198, 18, 0, 0], 15),
    Prefix::constant([198, 51, 100, 0], 24),
    Prefix::constant([203, 0, 113, 0], 24),
    Prefix::constant([224, 0, 0, 0], 3),
    Prefix::constant([168, 63, 129, 16], 32),
];
/// The one of a table's two names that a load uses. A load defines the
/// table under the name not in use, and a second transaction deletes the
/// table under the other. The old table stands until the new one is whole,
/// and a drop in either table is final, so a table half made lets nothing
/// through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// The name that ends in `-a`.
    A,
    /// The name that ends in `-b`.
    B,
}

impl Side {
    /// The other name.
    pub fn other(self) -> Side {
        match self {
            Side::A => Side::B,
            Side::B => Side::A,
        }
    }

    /// The netwall's table's name on this side.
    pub fn netwall_name(self) -> &'static str {
        match self {
            Side::A => "pamir-netwall-a",
            Side::B => "pamir-netwall-b",
        }
    }

    /// The host's table's name on this side.
    pub fn host_name(self) -> &'static str {
        match self {
            Side::A => "pamir-host-a",
            Side::B => "pamir-host-b",
        }
    }
}

/// An entry of `opened`: a source, a destination, and the TCP port opened
/// from the one to the other. The source is one pod's address, one
/// namespace's block, or the whole range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Opened {
    /// The pod's address, the namespace's block, or the range.
    pub source: Prefix,
    /// The address or prefix opened.
    pub destination: Prefix,
    /// The TCP port opened.
    pub port: u16,
}

/// The values that render the netwall's table. The rest of the table is
/// fixed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetwallTable {
    /// The resolver's address, the one address in the namespace that
    /// answers a pod.
    pub resolver: Ipv4Addr,
    /// Every address the host holds, with its subnet.
    pub nodeaddrs: Vec<Prefix>,
    /// The destinations Pamir's config names for the netwall to drop.
    pub denied: Vec<Prefix>,
    /// The destinations the host sends out of a device that is not an
    /// uplink.
    pub routed: Vec<Prefix>,
    /// The operator's openings.
    pub opened: Vec<Opened>,
}

impl NetwallTable {
    /// The table as text, under its name on `side`.
    pub fn render(&self, side: Side) -> String {
        let mut text = String::new();
        begin(&mut text, side.netwall_name());
        address_set(
            &mut text,
            "nonpublic",
            "Addresses that are no one's to reach.",
            NON_PUBLIC.iter().map(ToString::to_string).collect(),
        );
        address_set(
            &mut text,
            "nodeaddrs",
            "Every address the host holds, and its subnet.",
            prefixes(&self.nodeaddrs),
        );
        address_set(
            &mut text,
            "denied",
            "The operator's own additions.",
            prefixes(&self.denied),
        );
        address_set(
            &mut text,
            "routed",
            "What the host sends out of no uplink.",
            prefixes(&self.routed),
        );
        opened_set(&mut text, "A pod, and what is opened for it.", &self.opened);
        let _ = write!(
            text,
            r#"
  # Before any routing decision, a pod's source must route back by its own
  # veth.
  chain prerouting {{
    type filter hook prerouting priority -150;
    iifname != "up" fib saddr . iif oif missing drop
  }}

  chain forward {{
    type filter hook forward priority 0; policy drop;
    # The netwall carries IPv4 alone.
    meta nfproto ipv6 drop
    # Replies to a pod, and nothing else in.
    iifname "up" ct state established,related accept
    # No packet with options.
    iifname != "up" ip hdrlength != 5 drop
    # No packet that connection tracking cannot place. The host translates
    # only what it tracks, so such a packet would leave with a pod's address.
    iifname != "up" ct state invalid drop
    iifname != "up" oifname "up" ip saddr . ip daddr . tcp dport @opened accept
    # The host itself, unless opened.
    iifname != "up" oifname "up" ip daddr @nodeaddrs drop
    iifname != "up" oifname "up" ip daddr @nonpublic drop
    iifname != "up" oifname "up" ip daddr @denied drop
    # A tunnel's routes, a tailnet's routes, or a second network's subnet.
    iifname != "up" oifname "up" ip daddr @routed drop
    # A pod to a public address.
    iifname != "up" oifname "up" meta l4proto {{ tcp, udp, icmp }} accept
  }}

  # Nothing is served in this namespace but DNS.
  chain input {{
    type filter hook input priority 0; policy drop;
    iifname != "up" ip daddr {resolver} meta l4proto {{ tcp, udp }} th dport 53 accept
  }}
}}
"#,
            resolver = self.resolver,
        );
        text
    }
}

/// The values that render the host's table. The rest of the table is fixed
/// text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostTable {
    /// The node's range. The host masquerades it.
    pub range: Range,
    /// A copy of the netwall's openings, so an opening for an address of
    /// the host's own reaches a service the host answers itself.
    pub opened: Vec<Opened>,
    /// The devices through which a pod's packets may leave the host.
    pub uplinks: Vec<DeviceName>,
    /// Whether the table drops what the host would forward between its
    /// other networks. It is there where forwarding was off before pamird
    /// first turned it on, and the config has not turned it off.
    pub forwarding_rule: bool,
}

impl HostTable {
    /// The table as text, under its name on `side`.
    pub fn render(&self, side: Side) -> String {
        let mut text = String::new();
        begin(&mut text, side.host_name());
        opened_set(&mut text, "A copy of the netwall's openings.", &self.opened);
        let mut uplinks: Vec<String> = self
            .uplinks
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect();
        uplinks.sort();
        uplinks.dedup();
        set(
            &mut text,
            "uplinks",
            "The devices that lead to the internet.",
            "type ifname;",
            uplinks,
        );
        let forwarding = if self.forwarding_rule {
            "    # Only where pamird turned IPv4's forwarding on.\n    \
             meta nfproto ipv4 iifname != \"pamir0\" oifname != \"pamir0\" drop\n"
        } else {
            ""
        };
        let _ = write!(
            text,
            r#"
  # A pod to this host itself.
  chain input {{
    type filter hook input priority 0;
    iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
    # No other host service, on any of its addresses.
    iifname "pamir0" drop
  }}

  chain nat {{
    type nat hook postrouting priority srcnat;
    ip saddr {range} oifname != "pamir0" masquerade
  }}

  chain forward {{
    type filter hook forward priority 0;
    iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
    # A pod leaves by an uplink, unless opened.
    iifname "pamir0" oifname != @uplinks drop
{forwarding}  }}
}}
"#,
            range = self.range,
        );
        text
    }
}

/// Begins the text of the table `name`. The text first adds the table and
/// deletes it, so a table already loaded under the name is replaced and not
/// added to, as after a crash between a load's two transactions. The other
/// name's table stands meanwhile, and a drop in either table is final.
fn begin(text: &mut String, name: &str) {
    let _ = writeln!(text, "table inet {name} {{}}");
    let _ = writeln!(text, "delete table inet {name}");
    let _ = writeln!(text, "table inet {name} {{");
}

/// The prefixes as one set's entries, merged.
fn prefixes(list: &[Prefix]) -> Vec<String> {
    merge(list.iter().copied())
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// Writes a set of addresses and prefixes.
fn address_set(text: &mut String, name: &str, comment: &str, elements: Vec<String>) {
    set(
        text,
        name,
        comment,
        "type ipv4_addr; flags interval;",
        elements,
    );
}

/// Writes `opened`, with entries that share no address and port, sorted.
/// nftables refuses an entry of a set of joined fields that falls inside one
/// it already holds, and the whole load with it: a node's opening, a
/// namespace's opening, and a pod's opening to one destination would each
/// hold the next.
fn opened_set(text: &mut String, comment: &str, opened: &[Opened]) {
    set(
        text,
        "opened",
        comment,
        "type ipv4_addr . ipv4_addr . inet_service; flags interval;",
        disjoint(opened)
            .iter()
            .map(|entry| format!("{} . {} . {}", entry.source, entry.destination, entry.port))
            .collect(),
    );
}

/// The entries with every overlap taken out, covering the same sources,
/// destinations, and ports: of the two ways to cut them, the one that gives
/// fewer entries. Openings of wide sources to narrow destinations, crossed
/// by openings of narrow sources to wide destinations, cut far smaller one
/// way than the other.
pub fn disjoint(opened: &[Opened]) -> Vec<Opened> {
    let by_source = cut(opened, true);
    let by_destination = cut(opened, false);
    if by_source.len() < by_destination.len() {
        by_source
    } else {
        by_destination
    }
}

/// The entries with every overlap taken out, cutting each entry's source
/// where `sources` is true, and its destination otherwise. Two prefixes
/// share an address only where one holds the other. So the entries are
/// taken widest first on the side not cut, and each keeps the part of its
/// cut side that no entry taken before covers, where that entry has the
/// same port and holds the entry's other side.
fn cut(opened: &[Opened], sources: bool) -> Vec<Opened> {
    let sides = |entry: &Opened| {
        if sources {
            (entry.destination, entry.source)
        } else {
            (entry.source, entry.destination)
        }
    };
    let mut entries = opened.to_vec();
    entries.sort_by_key(|entry| {
        let (kept, cut) = sides(entry);
        (kept.length(), cut.length(), *entry)
    });
    entries.dedup();
    let mut taken: BTreeMap<(u16, Prefix), Vec<Prefix>> = BTreeMap::new();
    let mut found = Vec::new();
    for entry in entries {
        let (kept, cut) = sides(&entry);
        let covering: Vec<Prefix> = (0..=kept.length())
            .filter_map(|length| {
                taken.get(&(entry.port, Prefix::containing(kept.network(), length)))
            })
            .flatten()
            .copied()
            .collect();
        for piece in cut.without(&covering) {
            taken.entry((entry.port, kept)).or_default().push(piece);
            found.push(if sources {
                Opened {
                    source: piece,
                    ..entry
                }
            } else {
                Opened {
                    destination: piece,
                    ..entry
                }
            });
        }
    }
    found.sort();
    found
}

/// Writes one set: its comment, its type, and its entries one to a line.
fn set(text: &mut String, name: &str, comment: &str, kind: &str, elements: Vec<String>) {
    let _ = writeln!(text, "  # {comment}");
    let _ = writeln!(text, "  set {name} {{");
    let _ = writeln!(text, "    {kind}");
    if let Some((last, others)) = elements.split_last() {
        let _ = writeln!(text, "    elements = {{");
        for element in others {
            let _ = writeln!(text, "      {element},");
        }
        let _ = writeln!(text, "      {last}");
        let _ = writeln!(text, "    }}");
    }
    let _ = writeln!(text, "  }}");
}
