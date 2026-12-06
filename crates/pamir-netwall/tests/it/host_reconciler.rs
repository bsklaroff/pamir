use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write,
};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    kernel::{RTM_NEWADDR, RTM_NEWROUTE, RTM_NEWRULE},
    messages,
    route::{Address, Route, Rule},
};
use pamir_netwall::{
    HostAddress, HostListing, HostReconciler, HostRoute, HostRule, HostState, HostTableName, Range,
    Uplinks, host_address, host_route, host_rule,
};

use crate::recorded;

/// A route on the link in `table`, by `devices`, with no gateway.
fn route(table: u32, destination: &str, devices: &[u32]) -> Result<HostRoute, Box<dyn Error>> {
    Ok(HostRoute {
        table,
        destination: destination.parse()?,
        devices: devices.to_vec(),
        vias: Vec::new(),
    })
}

/// The pods' return route through the netwall's end, by `pamir0`.
fn range_route() -> Result<HostRoute, Box<dyn Error>> {
    Ok(HostRoute {
        vias: vec!["10.250.0.2".parse()?],
        ..route(254, "10.250.0.0/16", &[6])?
    })
}

/// The pods' return rule.
fn pods_return_rule() -> Result<HostRule, Box<dyn Error>> {
    Ok(HostRule {
        priority: 1000,
        destination: Some("10.250.0.0/16".parse()?),
        table: 254,
        plain: true,
        protocol: 147,
    })
}

/// A host with `wan0` as its uplink, `pamir0` with the host's end of the link,
/// the pods' return route through the netwall's end, and the pods' return rule.
fn listing() -> Result<HostListing, Box<dyn Error>> {
    Ok(HostListing {
        state: HostState {
            addresses: vec![
                HostAddress {
                    device: 2,
                    local: "45.1.1.2".parse()?,
                    address: "45.1.1.2".parse()?,
                    length: 24,
                },
                HostAddress {
                    device: 6,
                    local: "10.250.0.3".parse()?,
                    address: "10.250.0.3".parse()?,
                    length: 31,
                },
            ],
            routes: vec![route(254, "0.0.0.0/0", &[2])?, range_route()?],
            devices: BTreeMap::from([
                (1, "lo".to_owned()),
                (2, "wan0".to_owned()),
                (4, "tun1".to_owned()),
                (6, "pamir0".to_owned()),
            ]),
        },
        rules: vec![pods_return_rule()?],
        down: BTreeSet::new(),
    })
}

/// The first reading gives the three sets, and loads both tables. A reading
/// that changes nothing answers nothing. A tunnel's 300 routes, read at
/// once, load the netwall's table once. An address with a peer puts its
/// prefixes in `nodeaddrs`. A default route that moves to the tunnel loads
/// the host's table and reports the uplinks.
#[test]
fn reconciles_the_host() -> Result<(), Box<dyn Error>> {
    let mut reconciler = HostReconciler::new(Uplinks::DefaultRoutes, Range::DEFAULT);
    let mut outcomes = String::new();
    let mut host = listing()?;
    writeln!(outcomes, "first reading: {:?}", reconciler.read(&host))?;
    writeln!(outcomes, "  sets: {:?}", reconciler.sets())?;
    writeln!(outcomes, "the same again: {:?}", reconciler.read(&host))?;

    for third in 0..=255_u8 {
        host.state
            .routes
            .push(route(254, &format!("151.{third}.0.0/16"), &[4])?);
    }
    for third in 0..44_u8 {
        host.state
            .routes
            .push(route(254, &format!("152.{third}.0.0/16"), &[4])?);
    }
    writeln!(outcomes, "300 routes by tun1: {:?}", reconciler.read(&host))?;
    writeln!(
        outcomes,
        "  routed: {:?}",
        reconciler
            .sets()
            .routed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    )?;

    host.state.addresses.push(HostAddress {
        device: 4,
        local: "10.8.0.2".parse()?,
        address: "10.8.0.1".parse()?,
        length: 32,
    });
    writeln!(
        outcomes,
        "an address with a peer on tun1: {:?}",
        reconciler.read(&host)
    )?;

    host.state.routes[0] = route(254, "0.0.0.0/0", &[4])?;
    writeln!(
        outcomes,
        "the default moved to tun1: {:?}",
        reconciler.read(&host)
    )?;
    assert_snapshot!(outcomes, @r#"
    first reading: [LoadNetwall, LoadHost, ReportUplinks([DeviceName("wan0")])]
      sets: HostSets { uplinks: [DeviceName("wan0")], nodeaddrs: [Prefix { network: 10.250.0.2, length: 31 }, Prefix { network: 45.1.1.0, length: 24 }], routed: [], inside_range: [], unusable_uplinks: [] }
    the same again: []
    300 routes by tun1: [LoadNetwall]
      routed: ["151.0.0.0/8", "152.0.0.0/11", "152.32.0.0/13", "152.40.0.0/14"]
    an address with a peer on tun1: [LoadNetwall]
    the default moved to tun1: [LoadNetwall, LoadHost, ReportUplinks([DeviceName("tun1")])]
    "#);
    Ok(())
}

/// pamird puts back each of its own things that another program changed. A
/// removed rule is added again, and so is a removed route. A removed `pamir0`
/// is made again. A `pamir0` set down is set up again, and its route, which the
/// kernel removed with it, put back. The host's end of the link removed from
/// `pamir0` is put back, and its route with it, and so is the link's `/31`
/// where another program left the host's end as a `/32`, since the route needs
/// the netwall's end on the link. A route of the range's identity that drops
/// what it takes, or one by `pamir0` with no gateway, takes the place of the
/// pods' return route. The pods' return route is put back. A rule like the
/// pods' return rule with a source of its own, or with no protocol, is not the
/// pods' return rule.
#[test]
fn puts_back_what_is_pamirds() -> Result<(), Box<dyn Error>> {
    let mut reconciler = HostReconciler::new(Uplinks::DefaultRoutes, Range::DEFAULT);
    let host = listing()?;
    reconciler.read(&host);
    let mut outcomes = String::new();

    let no_rule = HostListing {
        rules: Vec::new(),
        ..host.clone()
    };
    writeln!(
        outcomes,
        "the rule removed: {:?}",
        reconciler.read(&no_rule)
    )?;
    let lookalikes = HostListing {
        rules: vec![
            HostRule {
                plain: false,
                ..pods_return_rule()?
            },
            HostRule {
                protocol: 0,
                ..pods_return_rule()?
            },
        ],
        ..host.clone()
    };
    writeln!(
        outcomes,
        "only lookalikes of the rule: {:?}",
        reconciler.read(&lookalikes)
    )?;

    let mut no_route = host.clone();
    no_route.state.routes.truncate(1);
    writeln!(
        outcomes,
        "the route removed: {:?}",
        reconciler.read(&no_route)
    )?;
    let mut blackhole = host.clone();
    blackhole.state.routes[1] = HostRoute {
        vias: Vec::new(),
        ..route(254, "10.250.0.0/16", &[])?
    };
    writeln!(
        outcomes,
        "a blackhole in its place: {:?}",
        reconciler.read(&blackhole)
    )?;
    let mut no_gateway = host.clone();
    no_gateway.state.routes[1] = HostRoute {
        vias: Vec::new(),
        ..range_route()?
    };
    writeln!(
        outcomes,
        "a route by pamir0 with no gateway in its place: {:?}",
        reconciler.read(&no_gateway)
    )?;

    let mut down = no_route.clone();
    down.down.insert(6);
    writeln!(outcomes, "pamir0 set down: {:?}", reconciler.read(&down))?;
    let mut unaddressed = no_route.clone();
    unaddressed.state.addresses.truncate(1);
    writeln!(
        outcomes,
        "pamir0's address removed: {:?}",
        reconciler.read(&unaddressed)
    )?;
    let mut narrowed = no_route.clone();
    narrowed.state.addresses[1].length = 32;
    writeln!(
        outcomes,
        "pamir0's address left as a /32: {:?}",
        reconciler.read(&narrowed)
    )?;
    let mut removed = unaddressed.clone();
    removed.state.devices.remove(&6);
    writeln!(outcomes, "pamir0 removed: {:?}", reconciler.read(&removed))?;
    writeln!(outcomes, "all put back: {:?}", reconciler.read(&host))?;
    assert_snapshot!(outcomes, @"
    the rule removed: [RestoreRule]
    only lookalikes of the rule: [RestoreRule]
    the route removed: [RestoreRoute]
    a blackhole in its place: [ReportInsideRange([Prefix { network: 10.250.0.0, length: 16 }]), RestoreRoute]
    a route by pamir0 with no gateway in its place: [RestoreRoute]
    pamir0 set down: [SetPamir0Up, RestoreRoute]
    pamir0's address removed: [LoadNetwall, RestorePamir0Address, RestoreRoute]
    pamir0's address left as a /32: [LoadNetwall, RestorePamir0Address, RestoreRoute]
    pamir0 removed: [LoadNetwall, RemakeLink]
    all put back: [LoadNetwall]
    ");
    Ok(())
}

/// A route inside the range in the main table is reported when it comes,
/// and not again while it stays. Two routes to one destination, one by an
/// uplink and one by a tunnel, keep the destination in `routed`. A first
/// reading with no uplink still loads the host's table and reports the
/// uplinks, since nothing was loaded before it. With an uplink named in the
/// settings, a default route that moves leaves the uplinks alone. A default
/// route by a device whose name Pamir does not take is reported when it
/// comes, and not again while it stays, whether the uplinks are named or
/// not. A load that failed is asked for again at the next reading, though
/// nothing changed, and only then, also where that reading changes the
/// table's sets.
#[test]
fn reports_and_works_out_the_sets() -> Result<(), Box<dyn Error>> {
    let mut reconciler = HostReconciler::new(Uplinks::DefaultRoutes, Range::DEFAULT);
    let host = listing()?;
    reconciler.read(&host);
    let mut outcomes = String::new();

    let mut inside = host.clone();
    inside.state.routes.push(route(254, "10.250.7.0/24", &[2])?);
    writeln!(
        outcomes,
        "a route inside the range by wan0: {:?}",
        reconciler.read(&inside)
    )?;
    writeln!(outcomes, "the same again: {:?}", reconciler.read(&inside))?;
    writeln!(outcomes, "removed: {:?}", reconciler.read(&host))?;

    reconciler.load_failed(HostTableName::Netwall);
    reconciler.load_failed(HostTableName::Host);
    writeln!(
        outcomes,
        "both loads failed, the host the same: {:?}",
        reconciler.read(&host)
    )?;
    writeln!(outcomes, "the same again: {:?}", reconciler.read(&host))?;
    reconciler.load_failed(HostTableName::Netwall);
    let mut addressed = host.clone();
    addressed.state.addresses.push(HostAddress {
        device: 2,
        local: "45.1.2.2".parse()?,
        address: "45.1.2.2".parse()?,
        length: 24,
    });
    writeln!(
        outcomes,
        "a load failed, then an address added on wan0: {:?}",
        reconciler.read(&addressed)
    )?;
    writeln!(
        outcomes,
        "the same again: {:?}",
        reconciler.read(&addressed)
    )?;
    reconciler.read(&host);

    let mut unusable = host.clone();
    unusable.state.devices.insert(9, "tun+0".to_owned());
    unusable.state.routes.push(route(254, "0.0.0.0/0", &[9])?);
    writeln!(
        outcomes,
        "a default route by tun+0: {:?}",
        reconciler.read(&unusable)
    )?;
    writeln!(outcomes, "the same again: {:?}", reconciler.read(&unusable))?;
    reconciler.read(&host);

    let mut both = host.clone();
    both.state.routes.push(route(254, "1.2.3.0/24", &[4])?);
    both.state.routes.push(route(254, "1.2.3.0/24", &[2])?);
    writeln!(
        outcomes,
        "1.2.3.0/24 by tun1 and by wan0: {:?}, routed {:?}",
        reconciler.read(&both),
        reconciler.sets().routed
    )?;

    let mut bare = HostReconciler::new(Uplinks::DefaultRoutes, Range::DEFAULT);
    let mut no_uplink = host.clone();
    no_uplink.state.routes.remove(0);
    writeln!(
        outcomes,
        "a first reading with no uplink: {:?}",
        bare.read(&no_uplink)
    )?;

    let mut by_name = HostReconciler::new("wan0".parse()?, Range::DEFAULT);
    by_name.read(&host);
    let mut moved = host.clone();
    moved.state.routes[0] = route(254, "0.0.0.0/0", &[4])?;
    writeln!(
        outcomes,
        "with wan0 named, the default moved to tun1: {:?}, uplinks {:?}",
        by_name.read(&moved),
        by_name.sets().uplinks
    )?;
    writeln!(
        outcomes,
        "with wan0 named, a default route by tun+0: {:?}",
        by_name.read(&unusable)
    )?;
    assert_snapshot!(outcomes, @r#"
    a route inside the range by wan0: [ReportInsideRange([Prefix { network: 10.250.7.0, length: 24 }])]
    the same again: []
    removed: []
    both loads failed, the host the same: [LoadNetwall, LoadHost]
    the same again: []
    a load failed, then an address added on wan0: [LoadNetwall]
    the same again: []
    a default route by tun+0: [ReportUnusableUplinks(["tun+0"])]
    the same again: []
    1.2.3.0/24 by tun1 and by wan0: [LoadNetwall], routed [Prefix { network: 1.2.3.0, length: 24 }]
    a first reading with no uplink: [LoadNetwall, LoadHost, ReportUplinks([])]
    with wan0 named, the default moved to tun1: [], uplinks [DeviceName("wan0")]
    with wan0 named, a default route by tun+0: [ReportUnusableUplinks(["tun+0"])]
    "#);
    Ok(())
}

/// The kernel's recorded answers about addresses, routes, and rules, read as
/// the reconciler holds them. Only unicast routes, routes that drop or refuse
/// what they take, and the main table's throw routes are kept, so the local
/// table's routes, the broadcast routes, and table 52's throw route are none.
#[test]
fn reads_the_kernels_answers_as_the_reconciler_holds_them() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for recording in [
        include_str!("../../../pamir-netlink-messages/tests/it/recorded/addresses.hex"),
        include_str!("../../../pamir-netlink-messages/tests/it/recorded/routes.hex"),
        include_str!("../../../pamir-netlink-messages/tests/it/recorded/rules.hex"),
    ] {
        for bytes in recorded(recording)? {
            for message in messages(&bytes) {
                let message = message?;
                match message.kind {
                    RTM_NEWADDR => {
                        if let Some(address) = Address::read(&message)? {
                            writeln!(read, "{:?}", host_address(&address))?;
                        }
                    }
                    RTM_NEWROUTE => {
                        if let Some(route) = Route::read(&message)? {
                            writeln!(read, "{:?}", host_route(&route))?;
                        }
                    }
                    RTM_NEWRULE => {
                        if let Some(rule) = Rule::read(&message)? {
                            writeln!(read, "{:?}", host_rule(&rule))?;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    assert_snapshot!(read, @"
    HostAddress { device: 1, local: 127.0.0.1, address: 127.0.0.1, length: 8 }
    HostAddress { device: 4, local: 10.250.0.2, address: 10.250.0.2, length: 31 }
    HostAddress { device: 6, local: 45.2.2.2, address: 45.2.2.1, length: 32 }
    Some(HostRoute { table: 52, destination: Prefix { network: 10.9.1.0, length: 24 }, devices: [4, 6], vias: [] })
    None
    Some(HostRoute { table: 52, destination: Prefix { network: 104.16.0.0, length: 24 }, devices: [4, 6], vias: [10.250.0.3] })
    Some(HostRoute { table: 70000, destination: Prefix { network: 45.10.0.0, length: 24 }, devices: [6], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 10.9.0.0, length: 24 }, devices: [4], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 10.250.0.0, length: 16 }, devices: [4], vias: [10.250.0.3] })
    Some(HostRoute { table: 254, destination: Prefix { network: 10.250.0.2, length: 31 }, devices: [4], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 10.250.10.0, length: 24 }, devices: [], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 45.2.2.1, length: 32 }, devices: [6], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 45.9.0.0, length: 24 }, devices: [6], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 45.11.0.0, length: 24 }, devices: [], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 45.12.0.0, length: 24 }, devices: [], vias: [] })
    Some(HostRoute { table: 254, destination: Prefix { network: 45.13.0.0, length: 24 }, devices: [], vias: [] })
    None
    None
    None
    None
    None
    HostRule { priority: 0, destination: None, table: 255, plain: true, protocol: 2 }
    HostRule { priority: 1000, destination: Some(Prefix { network: 10.250.0.0, length: 16 }), table: 254, plain: true, protocol: 0 }
    HostRule { priority: 2000, destination: Some(Prefix { network: 45.10.0.0, length: 24 }), table: 70000, plain: true, protocol: 0 }
    HostRule { priority: 32766, destination: None, table: 254, plain: true, protocol: 2 }
    HostRule { priority: 32767, destination: None, table: 253, plain: true, protocol: 2 }
    ");
    Ok(())
}
