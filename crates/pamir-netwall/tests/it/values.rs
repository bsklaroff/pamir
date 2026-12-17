use std::{collections::BTreeMap, error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{
    BlockNumber, HeldBlock, HostAddress, HostRoute, HostState, Opening, PairNumber, Range,
    RunningPod, Serves, Uplinks, nodeaddrs, opened, routed, uplinks,
};

/// The devices of spike 40's host, by index.
fn devices() -> BTreeMap<u32, String> {
    [
        (1, "lo"),
        (2, "wan0"),
        (3, "wan1"),
        (4, "tun1"),
        (5, "ts0"),
        (6, "pamir0"),
        (7, "wan9"),
    ]
    .into_iter()
    .map(|(index, name)| (index, name.to_owned()))
    .collect()
}

/// A unicast route through a gateway, in `table`, by `devices`.
fn route(table: u32, destination: &str, devices: &[u32]) -> Result<HostRoute, Box<dyn Error>> {
    Ok(HostRoute {
        table,
        destination: destination.parse()?,
        devices: devices.to_vec(),
        vias: Vec::new(),
    })
}

/// Spike 40's edges for the uplinks: a default route in a table of its own,
/// the halves of OpenVPN's pair, one half alone, a default route that moved,
/// none for a moment, two at once, a route of two paths, and a setting that
/// names the devices whatever the routes say.
#[test]
fn works_out_the_uplinks() -> Result<(), Box<dyn Error>> {
    let mut found = String::new();
    for (case, routes, setting) in [
        (
            "a default route in table 52",
            vec![
                route(254, "0.0.0.0/0", &[2])?,
                route(52, "0.0.0.0/0", &[5])?,
            ],
            Uplinks::DefaultRoutes,
        ),
        (
            "both halves by tun1",
            vec![
                route(254, "0.0.0.0/0", &[2])?,
                route(254, "0.0.0.0/1", &[4])?,
                route(254, "128.0.0.0/1", &[4])?,
            ],
            Uplinks::DefaultRoutes,
        ),
        (
            "one half alone",
            vec![
                route(254, "0.0.0.0/0", &[2])?,
                route(254, "0.0.0.0/1", &[4])?,
            ],
            Uplinks::DefaultRoutes,
        ),
        (
            "each half by a device of its own",
            vec![
                route(254, "0.0.0.0/1", &[4])?,
                route(254, "128.0.0.0/1", &[5])?,
            ],
            Uplinks::DefaultRoutes,
        ),
        (
            "the default moved to wan1",
            vec![route(254, "0.0.0.0/0", &[3])?],
            Uplinks::DefaultRoutes,
        ),
        ("no default route", vec![], Uplinks::DefaultRoutes),
        (
            "two default routes",
            vec![
                route(254, "0.0.0.0/0", &[2])?,
                route(254, "0.0.0.0/0", &[3])?,
            ],
            Uplinks::DefaultRoutes,
        ),
        (
            "a default route of two paths",
            vec![route(254, "0.0.0.0/0", &[2, 3])?],
            Uplinks::DefaultRoutes,
        ),
        (
            "named, with the default by tun1",
            vec![route(254, "0.0.0.0/0", &[4])?],
            "wan1, wan0".parse()?,
        ),
    ] {
        let host = HostState {
            addresses: Vec::new(),
            routes,
            devices: devices(),
        };
        let names = uplinks(&setting, &host)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        writeln!(found, "{case}: {names:?}")?;
    }
    assert_snapshot!(found, @r#"
    a default route in table 52: ["ts0", "wan0"]
    both halves by tun1: ["tun1", "wan0"]
    one half alone: ["wan0"]
    each half by a device of its own: ["ts0", "tun1"]
    the default moved to wan1: ["wan1"]
    no default route: []
    two default routes: ["wan0", "wan1"]
    a default route of two paths: ["wan0", "wan1"]
    named, with the default by tun1: ["wan0", "wan1"]
    "#);
    Ok(())
}

/// `routed` holds what the host sends out of a device that is not an uplink: a
/// tunnel's routes, a tailnet's in a table of its own, and a second device's
/// own subnet even where it is an uplink's subnet too. It holds a route that
/// holds the range, such as a VPN's `0.0.0.0/4`, and a route by a device whose
/// name is not known. It leaves out the uplinks' routes, the default route, and
/// the routes by `pamir0`. It reports each route of the main table inside the
/// range by another device, an uplink's among them, since each would take the
/// replies to some pods. A tailnet's route inside the range in its own table
/// takes none, since the pods' return rule looks the range up in the main
/// table.
#[test]
fn works_out_routed() -> Result<(), Box<dyn Error>> {
    let host = HostState {
        addresses: Vec::new(),
        routes: vec![
            route(254, "0.0.0.0/0", &[2])?,
            route(254, "45.1.1.0/24", &[2])?,
            route(254, "45.1.1.0/24", &[3])?,
            route(254, "151.101.0.0/24", &[4])?,
            route(254, "10.8.0.0/30", &[4])?,
            route(52, "104.16.0.0/24", &[5])?,
            route(52, "100.100.1.0/30", &[5])?,
            route(254, "10.250.0.0/16", &[6])?,
            route(254, "10.250.0.2/31", &[6])?,
            route(254, "10.250.7.0/24", &[4])?,
            route(254, "10.0.0.0/8", &[4])?,
            route(254, "0.0.0.0/4", &[4])?,
            route(254, "151.101.1.0/24", &[2, 4])?,
            route(254, "10.250.9.0/24", &[2])?,
            route(52, "10.250.11.0/24", &[5])?,
            route(254, "198.51.100.0/24", &[2, 9])?,
        ],
        devices: devices(),
    };
    let uplinks = uplinks(&Uplinks::DefaultRoutes, &host);
    let routed = routed(&host, &uplinks, Range::DEFAULT);
    let mut found = String::new();
    writeln!(
        found,
        "uplinks: {:?}",
        uplinks.iter().map(ToString::to_string).collect::<Vec<_>>()
    )?;
    writeln!(
        found,
        "routed: {:?}",
        routed
            .prefixes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    )?;
    writeln!(
        found,
        "inside the range: {:?}",
        routed
            .inside_range
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    )?;
    assert_snapshot!(found, @r#"
    uplinks: ["wan0"]
    routed: ["0.0.0.0/4", "45.1.1.0/24", "100.100.1.0/30", "104.16.0.0/24", "151.101.0.0/23", "198.51.100.0/24"]
    inside the range: ["10.250.7.0/24", "10.250.9.0/24"]
    "#);
    Ok(())
}

/// A lone `/32` address on `device`, as a cloud or a tunnel gives one.
fn lone(device: u32, local: &str) -> Result<HostAddress, Box<dyn Error>> {
    Ok(HostAddress {
        device,
        local: local.parse()?,
        address: local.parse()?,
        length: 32,
    })
}

/// `nodeaddrs` written out.
fn listed(host: &HostState) -> Vec<String> {
    nodeaddrs(host).iter().map(ToString::to_string).collect()
}

/// Spike 40's table of addresses for `nodeaddrs`: an ordinary subnet, an
/// address with a peer, whose length applies to the far end, a lone address
/// whose gateway shows as a route on the link and as the default route's
/// gateway, and an address in a `/8`. A lone address takes the gateways its
/// routes go through: one named only with the `onlink` flag, and both of a
/// route of two paths. A gateway-less route on a lone address names no
/// neighbor: a `wg-quick` full tunnel's default route in table 51820, and
/// an "exclude private IPs" tunnel's prefixes in the main table, give
/// nothing, so pods may go through the tunnel.
#[test]
fn works_out_nodeaddrs() -> Result<(), Box<dyn Error>> {
    let spike = HostState {
        addresses: vec![
            HostAddress {
                device: 2,
                local: "45.1.1.2".parse()?,
                address: "45.1.1.2".parse()?,
                length: 24,
            },
            HostAddress {
                device: 4,
                local: "45.2.2.2".parse()?,
                address: "45.2.2.1".parse()?,
                length: 32,
            },
            lone(7, "45.3.3.3")?,
        ],
        routes: vec![
            route(254, "45.3.3.1", &[7])?,
            HostRoute {
                vias: vec!["45.3.3.1".parse()?],
                ..route(254, "0.0.0.0/0", &[7])?
            },
            route(254, "45.1.1.0/24", &[2])?,
        ],
        devices: devices(),
    };
    let flagged = HostState {
        addresses: vec![lone(3, "45.4.4.4")?],
        routes: vec![HostRoute {
            vias: vec!["45.4.4.1".parse()?],
            ..route(254, "0.0.0.0/0", &[3])?
        }],
        devices: devices(),
    };
    let two_gateways = HostState {
        addresses: vec![lone(3, "45.5.5.5")?],
        routes: vec![HostRoute {
            vias: vec!["45.5.5.1".parse()?, "45.5.5.2".parse()?],
            ..route(254, "0.0.0.0/0", &[3, 3])?
        }],
        devices: devices(),
    };
    let full_tunnel = HostState {
        addresses: vec![lone(4, "10.66.1.2")?],
        routes: vec![route(51820, "0.0.0.0/0", &[4])?],
        devices: devices(),
    };
    let private_excluded = HostState {
        addresses: vec![lone(4, "10.66.1.2")?],
        routes: vec![
            route(254, "0.0.0.0/5", &[4])?,
            route(254, "8.0.0.0/7", &[4])?,
            route(254, "11.0.0.0/8", &[4])?,
            route(254, "12.0.0.0/6", &[4])?,
        ],
        devices: devices(),
    };
    let wide = HostState {
        addresses: vec![HostAddress {
            device: 7,
            local: "45.0.0.9".parse()?,
            address: "45.0.0.9".parse()?,
            length: 8,
        }],
        routes: Vec::new(),
        devices: devices(),
    };
    let mut found = String::new();
    writeln!(found, "spike 40's host: {:?}", listed(&spike))?;
    writeln!(found, "a gateway named with onlink: {:?}", listed(&flagged))?;
    writeln!(found, "two gateways: {:?}", listed(&two_gateways))?;
    writeln!(found, "a wg-quick full tunnel: {:?}", listed(&full_tunnel))?;
    writeln!(
        found,
        "a tunnel that excludes private addresses: {:?}",
        listed(&private_excluded)
    )?;
    writeln!(found, "an address in a /8: {:?}", listed(&wide))?;
    assert_snapshot!(found, @r#"
    spike 40's host: ["45.1.1.0/24", "45.2.2.1", "45.2.2.2", "45.3.3.1", "45.3.3.3"]
    a gateway named with onlink: ["45.4.4.1", "45.4.4.4"]
    two gateways: ["45.5.5.1", "45.5.5.2", "45.5.5.5"]
    a wg-quick full tunnel: ["10.66.1.2"]
    a tunnel that excludes private addresses: ["10.66.1.2"]
    an address in a /8: ["45.0.0.0/8"]
    "#);
    Ok(())
}

/// Each form of an opening gives its entries: one operator pod's address
/// while it runs, a namespace's blocks, and the whole range. An opening for
/// an operator pod gives nothing for a tenant pod of the same name, nor for a
/// pod that is not running.
#[test]
fn works_out_opened() -> Result<(), Box<dyn Error>> {
    let range = Range::DEFAULT;
    let first = BlockNumber::FIRST;
    let third = BlockNumber::new(3).ok_or("no such block")?;
    let openings = vec![
        Opening {
            serves: Serves::OperatorPod {
                namespace: "web".parse()?,
                pod: "proxy".parse()?,
            },
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opening {
            serves: Serves::OperatorPod {
                namespace: "ci".parse()?,
                pod: "proxy".parse()?,
            },
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opening {
            serves: Serves::OperatorPod {
                namespace: "web".parse()?,
                pod: "stopped".parse()?,
            },
            destination: "10.1.2.3".parse()?,
            port: 443,
        },
        Opening {
            serves: Serves::Namespace("ci".parse()?),
            destination: "10.9.0.0/24".parse()?,
            port: 8080,
        },
        Opening {
            serves: Serves::Node,
            destination: "10.1.2.4".parse()?,
            port: 53,
        },
    ];
    let pods = vec![
        RunningPod {
            namespace: "web".parse()?,
            pod: "proxy".parse()?,
            operator: true,
            address: range.pair(first, PairNumber::new(2).ok_or("no pair")?).pod,
        },
        RunningPod {
            namespace: "ci".parse()?,
            pod: "proxy".parse()?,
            operator: false,
            address: range.pair(third, PairNumber::new(0).ok_or("no pair")?).pod,
        },
    ];
    let blocks = vec![
        HeldBlock {
            namespace: "web".parse()?,
            block: first,
        },
        HeldBlock {
            namespace: "ci".parse()?,
            block: third,
        },
        HeldBlock {
            namespace: "ci".parse()?,
            block: BlockNumber::LAST,
        },
    ];
    let mut found = String::new();
    for entry in opened(&openings, &pods, &blocks, range) {
        writeln!(
            found,
            "{} . {} . {}",
            entry.source, entry.destination, entry.port
        )?;
    }
    assert_snapshot!(found, @"
    10.250.0.0/16 . 10.1.2.4 . 53
    10.250.1.5 . 10.1.2.3 . 443
    10.250.3.0/24 . 10.9.0.0/24 . 8080
    10.250.255.0/24 . 10.9.0.0/24 . 8080
    ");
    Ok(())
}
