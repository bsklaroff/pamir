use std::error::Error;

use insta::assert_snapshot;
use pamir_netwall::{HostTable, NetwallTable, Opened, Range, Side, disjoint};

/// The default range with every set empty and the forwarding rule present:
/// the plan's own listing, for a reader to compare rule for rule.
#[test]
fn renders_the_default_tables() {
    let range = Range::DEFAULT;
    let netwall = NetwallTable {
        resolver: range.resolver(),
        nodeaddrs: Vec::new(),
        denied: Vec::new(),
        routed: Vec::new(),
        opened: Vec::new(),
    };
    let host = HostTable {
        range,
        opened: Vec::new(),
        uplinks: Vec::new(),
        forwarding_rule: true,
    };
    assert_snapshot!(netwall.render(Side::A), @r#"
    table inet pamir-netwall-a {}
    delete table inet pamir-netwall-a
    table inet pamir-netwall-a {
      # Addresses that are no one's to reach.
      set nonpublic {
        type ipv4_addr; flags interval;
        elements = {
          0.0.0.0/8,
          10.0.0.0/8,
          100.64.0.0/10,
          127.0.0.0/8,
          169.254.0.0/16,
          172.16.0.0/12,
          192.0.0.0/24,
          192.0.2.0/24,
          192.88.99.0/24,
          192.168.0.0/16,
          198.18.0.0/15,
          198.51.100.0/24,
          203.0.113.0/24,
          224.0.0.0/3,
          168.63.129.16
        }
      }
      # Every address the host holds, and its subnet.
      set nodeaddrs {
        type ipv4_addr; flags interval;
      }
      # The operator's own additions.
      set denied {
        type ipv4_addr; flags interval;
      }
      # What the host sends out of no uplink.
      set routed {
        type ipv4_addr; flags interval;
      }
      # A pod, and what is opened for it.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
      }

      # Before any routing decision, a pod's source must route back by its own
      # veth.
      chain prerouting {
        type filter hook prerouting priority -150;
        iifname != "up" fib saddr . iif oif missing drop
      }

      chain forward {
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
        iifname != "up" oifname "up" meta l4proto { tcp, udp, icmp } accept
      }

      # Nothing is served in this namespace but DNS.
      chain input {
        type filter hook input priority 0; policy drop;
        iifname != "up" ip daddr 10.250.0.1 meta l4proto { tcp, udp } th dport 53 accept
      }
    }
    "#);
    assert_snapshot!(host.render(Side::A), @r#"
    table inet pamir-host-a {}
    delete table inet pamir-host-a
    table inet pamir-host-a {
      # A copy of the netwall's openings.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
      }
      # The devices that lead to the internet.
      set uplinks {
        type ifname;
      }

      # A pod to this host itself.
      chain input {
        type filter hook input priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # No other host service, on any of its addresses.
        iifname "pamir0" drop
      }

      chain nat {
        type nat hook postrouting priority srcnat;
        ip saddr 10.250.0.0/16 oifname != "pamir0" masquerade
      }

      chain forward {
        type filter hook forward priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # A pod leaves by an uplink, unless opened.
        iifname "pamir0" oifname != @uplinks drop
        # Only where pamird turned IPv4's forwarding on.
        meta nfproto ipv4 iifname != "pamir0" oifname != "pamir0" drop
      }
    }
    "#);
}

/// Spike 40's host, with the values its report gives: its subnet in
/// `nodeaddrs`, an address and a prefix in `denied`, the six prefixes it
/// routed out of devices that were not uplinks, its pod's opening to a
/// neighbour's port 80, and `wan0` as its uplink.
#[test]
fn renders_every_set_with_entries() -> Result<(), Box<dyn Error>> {
    let range = Range::DEFAULT;
    let opened = vec![Opened {
        source: "10.250.1.1".parse()?,
        destination: "45.1.1.7".parse()?,
        port: 80,
    }];
    let netwall = NetwallTable {
        resolver: range.resolver(),
        nodeaddrs: vec!["45.1.1.0/24".parse()?, "45.1.1.2".parse()?],
        denied: vec!["93.184.216.34".parse()?, "151.101.0.0/24".parse()?],
        routed: vec![
            "45.1.1.0/24".parse()?,
            "100.100.1.0/30".parse()?,
            "104.16.0.0/24".parse()?,
            "151.101.0.0/24".parse()?,
            "172.17.0.0/16".parse()?,
            "172.30.1.0/30".parse()?,
        ],
        opened: opened.clone(),
    };
    let host = HostTable {
        range,
        opened,
        uplinks: vec!["wan0".parse()?],
        forwarding_rule: true,
    };
    assert_snapshot!(netwall.render(Side::B), @r#"
    table inet pamir-netwall-b {}
    delete table inet pamir-netwall-b
    table inet pamir-netwall-b {
      # Addresses that are no one's to reach.
      set nonpublic {
        type ipv4_addr; flags interval;
        elements = {
          0.0.0.0/8,
          10.0.0.0/8,
          100.64.0.0/10,
          127.0.0.0/8,
          169.254.0.0/16,
          172.16.0.0/12,
          192.0.0.0/24,
          192.0.2.0/24,
          192.88.99.0/24,
          192.168.0.0/16,
          198.18.0.0/15,
          198.51.100.0/24,
          203.0.113.0/24,
          224.0.0.0/3,
          168.63.129.16
        }
      }
      # Every address the host holds, and its subnet.
      set nodeaddrs {
        type ipv4_addr; flags interval;
        elements = {
          45.1.1.0/24
        }
      }
      # The operator's own additions.
      set denied {
        type ipv4_addr; flags interval;
        elements = {
          93.184.216.34,
          151.101.0.0/24
        }
      }
      # What the host sends out of no uplink.
      set routed {
        type ipv4_addr; flags interval;
        elements = {
          45.1.1.0/24,
          100.100.1.0/30,
          104.16.0.0/24,
          151.101.0.0/24,
          172.17.0.0/16,
          172.30.1.0/30
        }
      }
      # A pod, and what is opened for it.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
        elements = {
          10.250.1.1 . 45.1.1.7 . 80
        }
      }

      # Before any routing decision, a pod's source must route back by its own
      # veth.
      chain prerouting {
        type filter hook prerouting priority -150;
        iifname != "up" fib saddr . iif oif missing drop
      }

      chain forward {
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
        iifname != "up" oifname "up" meta l4proto { tcp, udp, icmp } accept
      }

      # Nothing is served in this namespace but DNS.
      chain input {
        type filter hook input priority 0; policy drop;
        iifname != "up" ip daddr 10.250.0.1 meta l4proto { tcp, udp } th dport 53 accept
      }
    }
    "#);
    assert_snapshot!(host.render(Side::B), @r#"
    table inet pamir-host-b {}
    delete table inet pamir-host-b
    table inet pamir-host-b {
      # A copy of the netwall's openings.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
        elements = {
          10.250.1.1 . 45.1.1.7 . 80
        }
      }
      # The devices that lead to the internet.
      set uplinks {
        type ifname;
        elements = {
          "wan0"
        }
      }

      # A pod to this host itself.
      chain input {
        type filter hook input priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # No other host service, on any of its addresses.
        iifname "pamir0" drop
      }

      chain nat {
        type nat hook postrouting priority srcnat;
        ip saddr 10.250.0.0/16 oifname != "pamir0" masquerade
      }

      chain forward {
        type filter hook forward priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # A pod leaves by an uplink, unless opened.
        iifname "pamir0" oifname != @uplinks drop
        # Only where pamird turned IPv4's forwarding on.
        meta nfproto ipv4 iifname != "pamir0" oifname != "pamir0" drop
      }
    }
    "#);
    Ok(())
}

/// Openings that share an address and a port are rendered as entries that do
/// not, since nftables refuses the whole table for one entry inside another.
/// A node's opening, a namespace's opening, and a pod's opening to one
/// destination leave the node's opening alone. Two that cross, one wider in
/// its source and the other in its destination, keep the first and the rest
/// of the second. Openings on other ports stay as they are.
#[test]
fn renders_openings_that_overlap() -> Result<(), Box<dyn Error>> {
    let opening = |source: &str, destination: &str, port| -> Result<Opened, Box<dyn Error>> {
        Ok(Opened {
            source: source.parse()?,
            destination: destination.parse()?,
            port,
        })
    };
    let opened = vec![
        opening("10.250.3.5", "10.1.2.3", 443)?,
        opening("10.250.3.0/24", "10.1.2.3", 443)?,
        opening("10.250.0.0/16", "10.1.2.3", 443)?,
        opening("10.250.0.0/16", "10.1.0.0/24", 8080)?,
        opening("10.250.255.255", "10.1.0.0/16", 8080)?,
        opening("10.250.3.5", "10.1.2.3", 22)?,
    ];
    let lines: Vec<String> = disjoint(&opened)
        .iter()
        .map(|entry| format!("{} . {} . {}", entry.source, entry.destination, entry.port))
        .collect();
    assert_snapshot!(lines.join("\n"), @"
    10.250.0.0/16 . 10.1.0.0/24 . 8080
    10.250.0.0/16 . 10.1.2.3 . 443
    10.250.3.5 . 10.1.2.3 . 22
    10.250.255.255 . 10.1.1.0/24 . 8080
    10.250.255.255 . 10.1.2.0/23 . 8080
    10.250.255.255 . 10.1.4.0/22 . 8080
    10.250.255.255 . 10.1.8.0/21 . 8080
    10.250.255.255 . 10.1.16.0/20 . 8080
    10.250.255.255 . 10.1.32.0/19 . 8080
    10.250.255.255 . 10.1.64.0/18 . 8080
    10.250.255.255 . 10.1.128.0/17 . 8080
    ");
    Ok(())
}

/// Openings that overlap by the hundreds are made disjoint: the node's
/// opening to one address, and in each of the 254 blocks a namespace's
/// opening to `45.0.0.0/8` and a pod's opening to `45.1.0.0/16`. The node's
/// opening crosses each namespace's opening, and the namespace's opening
/// covers the pod's opening.
/// `disjoint` takes the entries in two passes, one for each way of cutting
/// them, so the test ends at once.
#[test]
fn renders_hundreds_of_openings_that_overlap() -> Result<(), Box<dyn Error>> {
    let mut opened = vec![Opened {
        source: "10.250.0.0/16".parse()?,
        destination: "45.1.2.3".parse()?,
        port: 443,
    }];
    for block in 1..=254 {
        opened.push(Opened {
            source: format!("10.250.{block}.0/24").parse()?,
            destination: "45.0.0.0/8".parse()?,
            port: 443,
        });
        opened.push(Opened {
            source: format!("10.250.{block}.1").parse()?,
            destination: "45.1.0.0/16".parse()?,
            port: 443,
        });
    }
    let entries = disjoint(&opened);
    let mut lines = vec![format!("{} entries", entries.len())];
    lines.extend(
        entries
            .iter()
            .filter(|entry| entry.source.network().octets()[2] <= 1)
            .map(|entry| format!("{} . {} . {}", entry.source, entry.destination, entry.port)),
    );
    assert_snapshot!(lines.join("\n"), @"
    256 entries
    10.250.0.0/24 . 45.1.2.3 . 443
    10.250.1.0/24 . 45.0.0.0/8 . 443
    ");
    Ok(())
}

/// Another range shows in two places: the resolver's address in the
/// netwall's `input` rule, and the range in the host's `nat` rule. The host's
/// table with no forwarding rule shows the one rule that comes and goes.
#[test]
fn renders_another_range_and_no_forwarding_rule() -> Result<(), Box<dyn Error>> {
    let range: Range = "172.31.0.0/16".parse()?;
    let netwall = NetwallTable {
        resolver: range.resolver(),
        nodeaddrs: Vec::new(),
        denied: Vec::new(),
        routed: Vec::new(),
        opened: Vec::new(),
    };
    let host = HostTable {
        range,
        opened: Vec::new(),
        uplinks: vec!["eth1".parse()?, "eth0".parse()?],
        forwarding_rule: false,
    };
    assert_snapshot!(netwall.render(Side::A), @r#"
    table inet pamir-netwall-a {}
    delete table inet pamir-netwall-a
    table inet pamir-netwall-a {
      # Addresses that are no one's to reach.
      set nonpublic {
        type ipv4_addr; flags interval;
        elements = {
          0.0.0.0/8,
          10.0.0.0/8,
          100.64.0.0/10,
          127.0.0.0/8,
          169.254.0.0/16,
          172.16.0.0/12,
          192.0.0.0/24,
          192.0.2.0/24,
          192.88.99.0/24,
          192.168.0.0/16,
          198.18.0.0/15,
          198.51.100.0/24,
          203.0.113.0/24,
          224.0.0.0/3,
          168.63.129.16
        }
      }
      # Every address the host holds, and its subnet.
      set nodeaddrs {
        type ipv4_addr; flags interval;
      }
      # The operator's own additions.
      set denied {
        type ipv4_addr; flags interval;
      }
      # What the host sends out of no uplink.
      set routed {
        type ipv4_addr; flags interval;
      }
      # A pod, and what is opened for it.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
      }

      # Before any routing decision, a pod's source must route back by its own
      # veth.
      chain prerouting {
        type filter hook prerouting priority -150;
        iifname != "up" fib saddr . iif oif missing drop
      }

      chain forward {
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
        iifname != "up" oifname "up" meta l4proto { tcp, udp, icmp } accept
      }

      # Nothing is served in this namespace but DNS.
      chain input {
        type filter hook input priority 0; policy drop;
        iifname != "up" ip daddr 172.31.0.1 meta l4proto { tcp, udp } th dport 53 accept
      }
    }
    "#);
    assert_snapshot!(host.render(Side::A), @r#"
    table inet pamir-host-a {}
    delete table inet pamir-host-a
    table inet pamir-host-a {
      # A copy of the netwall's openings.
      set opened {
        type ipv4_addr . ipv4_addr . inet_service; flags interval;
      }
      # The devices that lead to the internet.
      set uplinks {
        type ifname;
        elements = {
          "eth0",
          "eth1"
        }
      }

      # A pod to this host itself.
      chain input {
        type filter hook input priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # No other host service, on any of its addresses.
        iifname "pamir0" drop
      }

      chain nat {
        type nat hook postrouting priority srcnat;
        ip saddr 172.31.0.0/16 oifname != "pamir0" masquerade
      }

      chain forward {
        type filter hook forward priority 0;
        iifname "pamir0" ip saddr . ip daddr . tcp dport @opened accept
        # A pod leaves by an uplink, unless opened.
        iifname "pamir0" oifname != @uplinks drop
      }
    }
    "#);
    Ok(())
}
