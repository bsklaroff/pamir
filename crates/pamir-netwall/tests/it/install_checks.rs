use std::{collections::BTreeMap, error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netwall::{
    Device, Facts, HostAddress, HostRoute, HostState, Pamir0, Program, Requested, Service,
    Settings, Shown, UnitState, decide, drop_chains, listed_ids, pamir0, plan_commands,
    plan_services, primary_gids, subordinate_ids, units_shown,
};

/// A route through a gateway in `table`, by `devices`.
fn route(table: u32, destination: &str, devices: &[u32]) -> Result<HostRoute, Box<dyn Error>> {
    Ok(HostRoute {
        table,
        destination: destination.parse()?,
        devices: devices.to_vec(),
        vias: Vec::new(),
    })
}

/// Spike 40's host, with a tailnet that routes part of `10.251.0.0/16` in a
/// table of its own, and an address on a public `/24`.
fn host() -> Result<HostState, Box<dyn Error>> {
    Ok(HostState {
        addresses: vec![HostAddress {
            device: 2,
            local: "45.1.1.2".parse()?,
            address: "45.1.1.2".parse()?,
            length: 24,
        }],
        routes: vec![
            route(254, "0.0.0.0/0", &[2])?,
            route(52, "10.251.4.0/24", &[5])?,
        ],
        devices: BTreeMap::from([
            (1, "lo".to_owned()),
            (2, "wan0".to_owned()),
            (5, "ts0".to_owned()),
        ]),
    })
}

/// Spike 40's host where pamird runs: `pamir0` with the host's end of the
/// link, the kernel's route of the link, and the pods' return route.
fn running_node() -> Result<HostState, Box<dyn Error>> {
    let mut host = host()?;
    host.devices.insert(6, "pamir0".to_owned());
    host.addresses.push(HostAddress {
        device: 6,
        local: "10.250.0.3".parse()?,
        address: "10.250.0.3".parse()?,
        length: 31,
    });
    host.routes.push(route(254, "10.250.0.2/31", &[6])?);
    host.routes.push(route(254, "10.250.0.0/16", &[6])?);
    Ok(host)
}

/// Spike 40's host with a WireGuard tunnel, `wg0`, that carries public
/// addresses but no default route, as a VPN that leaves the private ranges
/// out does. Its prefixes reach up to `159.255.255.255`, 62% of the IPv4
/// addresses.
fn tunnel() -> Result<HostState, Box<dyn Error>> {
    let mut host = host()?;
    host.devices.insert(8, "wg0".to_owned());
    for destination in [
        "0.0.0.0/5",
        "8.0.0.0/7",
        "11.0.0.0/8",
        "12.0.0.0/6",
        "16.0.0.0/4",
        "32.0.0.0/3",
        "64.0.0.0/2",
        "128.0.0.0/3",
    ] {
        host.routes.push(HostRoute {
            ..route(254, destination, &[8])?
        });
    }
    Ok(host)
}

/// Spike 40's host with `wg0` carrying `0.0.0.0/1`, half the IPv4
/// addresses exactly.
fn half_tunnel() -> Result<HostState, Box<dyn Error>> {
    let mut host = host()?;
    host.devices.insert(8, "wg0".to_owned());
    host.routes.push(route(254, "0.0.0.0/1", &[8])?);
    Ok(host)
}

/// Spike 40's host with both halves of the internet, each a route of two
/// paths, over `wg0` and `wg1`.
fn two_tunnels() -> Result<HostState, Box<dyn Error>> {
    let mut host = host()?;
    host.devices.insert(8, "wg0".to_owned());
    host.devices.insert(9, "wg1".to_owned());
    host.routes.push(route(254, "0.0.0.0/1", &[8, 9])?);
    host.routes.push(route(254, "128.0.0.0/1", &[8, 9])?);
    Ok(host)
}

/// A host's accounts: a comment and a line of NIS's, which name no account, an
/// account whose uid is in a test's range, and one whose primary gid is.
const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
     #old:x:3000041478:3000041478::/home/old:/bin/sh\n\
     deploy:x:1000:1000::/home/deploy:/bin/bash\n\
     svc:x:3000107007:1000::/srv:/usr/sbin/nologin\n\
     builder:x:1001:3100049415::/srv/builder:/usr/sbin/nologin\n\
     +@netgroup::::::\n";

/// Each decision for a host install read: the default range where no route
/// takes it, and refused where a tailnet's route does, a named range refused
/// where a route takes it, a kept range reported where one has taken it since,
/// the default refused where a tailnet's `10.0.0.0/8` holds it or an address of
/// the host's own is inside it, a change of range refused while pods have
/// veths, also from the default where no settings file keeps one, an upgrade on
/// a node where pamird runs neither refused nor reported, since `pamir0`, its
/// address, and its routes take no range, a foreign `pamir0`, a lone `up`, and
/// a missing `nft` refused, and what pods will reach reported. A route with no
/// device, over a nexthop object, takes a range. Docker's forward chain is
/// reported with Docker's commands, and of ufw's chains only its IPv4 forward
/// chain is: its IPv6 one drops too, and the netwall's traffic is IPv4. A
/// bridge table's forward chain sees no routed packet, and is not reported. A
/// tunnel whose routes cover most of the internet without a default route is
/// reported where it is not an uplink, since pods reach none of what it
/// carries, and not once it is named among the uplinks. Half the addresses
/// exactly is reported, and a route over two tunnels counts toward both. A
/// default route by a device whose name Pamir does not take is reported, and
/// never as a device to name among the uplinks, and it is still a default
/// route. Under another root nothing is read and the options alone decide. Low
/// ports are kept where the relay's drop-in for them was found, and an option
/// turns them on or off. An id range is refused where it holds an account's uid
/// or a group's gid, the primary gid of an account among them, once each, and
/// where a subordinate range overlaps it, unless it is kept, which is then
/// reported. Its first and its last id count. It is taken where it is free. A
/// comment, a line of NIS's, and a subordinate range of no ids name none. A
/// settings file that names no id range keeps none, so the default is refused
/// where a subordinate range overlaps it.
#[test]
fn decides_for_the_netwall() -> Result<(), Box<dyn Error>> {
    let read = Facts {
        host: host()?,
        pamir0: Pamir0::Absent,
        pod_veths: 0,
        uids: listed_ids(PASSWD),
        gids: [
            listed_ids(
                "root:x:0:\ndeploy:x:1000:\nops:x:3100049408:deploy\nbuilder:x:3100049415:\n",
            ),
            primary_gids(PASSWD),
        ]
        .concat(),
        subordinate_uids: subordinate_ids("deploy:3200000000:65536\nnone:3400010000:0\n"),
        subordinate_gids: subordinate_ids("deploy:3200000000:65536\n"),
        drop_chains: drop_chains(include_str!("recorded/docker-chains.txt")),
        chains_unread: None,
        nft: true,
        program: Program::This,
        read: true,
    };
    let kept = Settings {
        range: "10.251.0.0/16".parse()?,
        ..Settings::default()
    };
    let mut decided = String::new();
    for (case, facts, file, requested) in [
        ("a first install", read.clone(), None, Requested::default()),
        (
            "a first install, where a tailnet routes the default range",
            Facts {
                host: HostState {
                    routes: [host()?.routes, vec![route(52, "10.250.0.0/16", &[5])?]].concat(),
                    ..host()?
                },
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "a named range a route takes",
            read.clone(),
            None,
            Requested {
                range: Some("10.251.0.0/16".parse()?),
                ..Requested::default()
            },
        ),
        (
            "an upgrade with a range taken since",
            read.clone(),
            Some(&kept),
            Requested::default(),
        ),
        (
            "a new range with pods running",
            Facts {
                pod_veths: 3,
                ..read.clone()
            },
            Some(&kept),
            Requested {
                range: Some("10.252.0.0/16".parse()?),
                ..Requested::default()
            },
        ),
        (
            "an upgrade on a node where pamird runs, with pods",
            Facts {
                host: running_node()?,
                pamir0: Pamir0::Ours,
                pod_veths: 3,
                ..read.clone()
            },
            Some(&Settings::default()),
            Requested::default(),
        ),
        (
            "the same node, its range and its id range named again",
            Facts {
                host: running_node()?,
                pamir0: Pamir0::Ours,
                pod_veths: 3,
                ..read.clone()
            },
            Some(&Settings::default()),
            Requested {
                range: Some("10.250.0.0/16".parse()?),
                id_range: Some("2113929216-2130706431".parse()?),
                ..Requested::default()
            },
        ),
        (
            "an id range that holds an account's uid",
            read.clone(),
            None,
            Requested {
                id_range: Some("3000041472-3000107007".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a kept id range that holds a group's gid",
            read.clone(),
            Some(&Settings {
                id_range: Some("3100049408-3100114943".parse()?),
                ..Settings::default()
            }),
            Requested::default(),
        ),
        (
            "an id range that subordinate ranges overlap",
            read.clone(),
            None,
            Requested {
                id_range: Some("3199991808-3200057343".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a kept id range that subordinate ranges overlap",
            read.clone(),
            Some(&Settings {
                id_range: Some("3199991808-3200057343".parse()?),
                ..Settings::default()
            }),
            Requested::default(),
        ),
        (
            "an upgrade from a settings file with no id range, where a subordinate range \
             overlaps the default",
            Facts {
                subordinate_uids: subordinate_ids("deploy:2113929216:65536\n"),
                ..read.clone()
            },
            Some(&Settings::default()),
            Requested::default(),
        ),
        (
            "a free id range",
            read.clone(),
            None,
            Requested {
                id_range: Some("3400007680-3400073215".parse()?),
                ..Requested::default()
            },
        ),
        (
            "an address of wan0 inside the default range",
            Facts {
                host: HostState {
                    addresses: [
                        host()?.addresses,
                        vec![HostAddress {
                            device: 2,
                            local: "10.250.7.1".parse()?,
                            address: "10.250.7.1".parse()?,
                            length: 32,
                        }],
                    ]
                    .concat(),
                    ..host()?
                },
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "a new range with pods running and no settings file",
            Facts {
                pod_veths: 3,
                ..read.clone()
            },
            None,
            Requested {
                range: Some("10.252.0.0/16".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a foreign pamir0, no nft, no program at /usr/local/bin/pamir, and a named uplink \
             not there",
            Facts {
                pamir0: Pamir0::Foreign,
                nft: false,
                program: Program::Missing,
                ..read.clone()
            },
            None,
            Requested {
                uplinks: Some("eth9".parse()?),
                ..Requested::default()
            },
        ),
        (
            "up alone in the netwall, another program at /usr/local/bin/pamir, and a route with \
             no device in 10.250.0.0/16",
            Facts {
                host: HostState {
                    routes: [host()?.routes, vec![route(254, "10.250.0.0/24", &[])?]].concat(),
                    ..host()?
                },
                pamir0: Pamir0::LoneUp,
                program: Program::Other,
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "a host on a tailnet's 10.0.0.0/8",
            Facts {
                host: HostState {
                    routes: [host()?.routes, vec![route(254, "10.0.0.0/8", &[5])?]].concat(),
                    ..host()?
                },
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "a named uplink on a host with no default route, chains unread",
            Facts {
                host: HostState {
                    routes: Vec::new(),
                    ..host()?
                },
                drop_chains: Vec::new(),
                chains_unread: Some("Operation not permitted".to_owned()),
                ..read.clone()
            },
            None,
            Requested {
                uplinks: Some("wan0".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a tunnel that leaves the private ranges out, not an uplink",
            Facts {
                host: tunnel()?,
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "the same tunnel named among the uplinks",
            Facts {
                host: tunnel()?,
                ..read.clone()
            },
            None,
            Requested {
                uplinks: Some("wan0, wg0".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a tunnel over half the addresses exactly",
            Facts {
                host: half_tunnel()?,
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "both halves over two tunnels, with wan0 named",
            Facts {
                host: two_tunnels()?,
                ..read.clone()
            },
            None,
            Requested {
                uplinks: Some("wan0".parse()?),
                ..Requested::default()
            },
        ),
        (
            "a default route by a device whose name Pamir does not take",
            Facts {
                host: HostState {
                    routes: [host()?.routes, vec![route(254, "0.0.0.0/0", &[9])?]].concat(),
                    devices: BTreeMap::from([
                        (1, "lo".to_owned()),
                        (2, "wan0".to_owned()),
                        (5, "ts0".to_owned()),
                        (9, "tun+0".to_owned()),
                    ]),
                    ..host()?
                },
                ..read.clone()
            },
            None,
            Requested::default(),
        ),
        (
            "the only default route by tun+0, with wan0 named",
            Facts {
                host: HostState {
                    routes: vec![route(254, "0.0.0.0/0", &[9])?],
                    devices: BTreeMap::from([
                        (1, "lo".to_owned()),
                        (2, "wan0".to_owned()),
                        (9, "tun+0".to_owned()),
                    ]),
                    ..host()?
                },
                ..read.clone()
            },
            None,
            Requested {
                uplinks: Some("wan0".parse()?),
                ..Requested::default()
            },
        ),
        (
            "another root",
            Facts::default(),
            None,
            Requested {
                low_ports: Some(true),
                ..Requested::default()
            },
        ),
    ] {
        let decision = decide(&facts, file, false, &requested);
        writeln!(
            decided,
            "{case}: range {}, id range {}, low ports {}",
            decision.settings.range,
            decision.settings.id_range_in_force(),
            decision.low_ports
        )?;
        for refusal in &decision.refusals {
            writeln!(decided, "  refused: {refusal}")?;
        }
        for report in &decision.reports {
            writeln!(decided, "  report: {report}")?;
        }
    }
    writeln!(
        decided,
        "the relay's drop-in found: low ports {}; and turned off: low ports {}",
        decide(&Facts::default(), None, true, &Requested::default()).low_ports,
        decide(
            &Facts::default(),
            None,
            true,
            &Requested {
                low_ports: Some(false),
                ..Requested::default()
            }
        )
        .low_ports
    )?;
    writeln!(
        decided,
        "ufw's chains: {:?}",
        drop_chains(include_str!("recorded/ufw-chains.txt"))
    )?;
    writeln!(
        decided,
        "a bridge table's chains: {:?}",
        drop_chains(
            "table bridge filter {\n\tchain forward {\n\t\ttype filter hook forward priority \
             filter; policy drop;\n\t}\n}\n"
        )
    )?;
    assert_snapshot!(decided, @r#"
    a first install: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a first install, where a tailnet routes the default range: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range 10.250.0.0/16 is taken by 10.250.0.0/16: name another with --range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a named range a route takes: range 10.251.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range 10.251.0.0/16 is taken by 10.251.4.0/24: name another with --range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an upgrade with a range taken since: range 10.251.0.0/16, id range 2113929216-2130706431, low ports false
      report: the range 10.251.0.0/16 is taken by 10.251.4.0/24: name another with --range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a new range with pods running: range 10.252.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range cannot change while pods have a veth in the netwall (3): stop them first
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an upgrade on a node where pamird runs, with pods: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    the same node, its range and its id range named again: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an id range that holds an account's uid: range 10.250.0.0/16, id range 3000041472-3000107007, low ports false
      refused: the id range 3000041472-3000107007 holds the uid of svc (3000107007), from /etc/passwd: name another with --id-range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a kept id range that holds a group's gid: range 10.250.0.0/16, id range 3100049408-3100114943, low ports false
      refused: the id range 3100049408-3100114943 holds the gid of ops (3100049408), builder (3100049415), from /etc/group or /etc/passwd: name another with --id-range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an id range that subordinate ranges overlap: range 10.250.0.0/16, id range 3199991808-3200057343, low ports false
      refused: the id range 3199991808-3200057343 overlaps the subordinate uids of deploy (3200000000-3200065535), from /etc/subuid: name another with --id-range
      refused: the id range 3199991808-3200057343 overlaps the subordinate gids of deploy (3200000000-3200065535), from /etc/subgid: name another with --id-range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a kept id range that subordinate ranges overlap: range 10.250.0.0/16, id range 3199991808-3200057343, low ports false
      report: the id range 3199991808-3200057343 overlaps the subordinate uids of deploy (3200000000-3200065535), from /etc/subuid: name another with --id-range
      report: the id range 3199991808-3200057343 overlaps the subordinate gids of deploy (3200000000-3200065535), from /etc/subgid: name another with --id-range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an upgrade from a settings file with no id range, where a subordinate range overlaps the default: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the id range 2113929216-2130706431 overlaps the subordinate uids of deploy (2113929216-2113994751), from /etc/subuid: name another with --id-range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a free id range: range 10.250.0.0/16, id range 3400007680-3400073215, low ports false
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    an address of wan0 inside the default range: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range 10.250.0.0/16 is taken by 10.250.7.1: name another with --range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a new range with pods running and no settings file: range 10.252.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range cannot change while pods have a veth in the netwall (3): stop them first
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a foreign pamir0, no nft, no program at /usr/local/bin/pamir, and a named uplink not there: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the host has a device named pamir0 that pamird did not make, and pamird touches none it did not make
      refused: nft is in none of /usr/local/sbin, /usr/local/bin, /usr/sbin, /usr/bin, /sbin, and /bin, where pamird's unit finds programs, and pamird applies its tables with it
      refused: /usr/local/bin/pamir is missing, and the units run the program from there: copy this program there, and run install from it
      report: the uplink eth9 is not on the host now
      report: the routes by wan0 cover 100% of the IPv4 addresses, but wan0 is not an uplink, so pods reach none of them: name wan0 among the uplinks to send pods through it
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    up alone in the netwall, another program at /usr/local/bin/pamir, and a route with no device in 10.250.0.0/16: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range 10.250.0.0/16 is taken by 10.250.0.0/24: name another with --range
      refused: the netwall's namespace has a device named up that pamird did not make, with no pamir0 on the host, and pamird touches none it did not make
      refused: this program is not /usr/local/bin/pamir, which the units run: run install from /usr/local/bin/pamir
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a host on a tailnet's 10.0.0.0/8: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      refused: the range 10.250.0.0/16 is taken by 10.0.0.0/8: name another with --range
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a named uplink on a host with no default route, chains unread: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: the host has no IPv4 default route: internet pods will have no internet
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the other programs' forward chains could not be listed, so a firewall that drops pamir0's traffic goes unseen: Operation not permitted
    a tunnel that leaves the private ranges out, not an uplink: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: the routes by wg0 cover 62% of the IPv4 addresses, but wg0 is not an uplink, so pods reach none of them: name wg0 among the uplinks to send pods through it
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    the same tunnel named among the uplinks: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0, wg0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a tunnel over half the addresses exactly: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: the routes by wg0 cover 50% of the IPv4 addresses, but wg0 is not an uplink, so pods reach none of them: name wg0 among the uplinks to send pods through it
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    both halves over two tunnels, with wan0 named: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: pods leave the host by wan0
      report: the routes by wg0 cover 100% of the IPv4 addresses, but wg0 is not an uplink, so pods reach none of them: name wg0 among the uplinks to send pods through it
      report: the routes by wg1 cover 100% of the IPv4 addresses, but wg1 is not an uplink, so pods reach none of them: name wg1 among the uplinks to send pods through it
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    a default route by a device whose name Pamir does not take: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: a default route leaves by tun+0, a device whose name Pamir does not take, so pods do not leave by it: rename the device
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    the only default route by tun+0, with wan0 named: range 10.250.0.0/16, id range 2113929216-2130706431, low ports false
      report: a default route leaves by tun+0, a device whose name Pamir does not take, so pods do not leave by it: rename the device
      report: pods leave the host by wan0
      report: pods will reach none of the host's own public addresses and subnets, 45.1.1.0/24, but through an opening
      report: the chain FORWARD of table ip filter drops forwarded packets by default: it must let pamir0's traffic through. The table looks like one Docker made: `iptables -I DOCKER-USER -i pamir0 -j ACCEPT` and `iptables -I DOCKER-USER -o pamir0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` let it through, until the next boot unless they are saved
    another root: range 10.250.0.0/16, id range 2113929216-2130706431, low ports true
    the relay's drop-in found: low ports true; and turned off: low ports false
    ufw's chains: [DropChain { family: "ip", table: "filter", chain: "FORWARD", firewall: Some(Ufw) }]
    a bridge table's chains: []
    "#);
    Ok(())
}

/// `pamir0` is pamird's where it and `up` are veths, each the other's peer.
/// One end without the other, another kind of device, or a veth paired
/// elsewhere is not. `up` alone, with no `pamir0`, is told apart, so the
/// refusal names the device that is there.
#[test]
fn tells_its_own_pamir0() -> Result<(), Box<dyn Error>> {
    let host = |veth, peer| {
        Some(Device {
            index: 6,
            veth,
            peer,
        })
    };
    let netwall = |veth, peer| {
        Some(Device {
            index: 2,
            veth,
            peer,
        })
    };
    let mut told = String::new();
    for (case, host, netwall) in [
        ("neither", None, None),
        ("a pair", host(true, Some(2)), netwall(true, Some(6))),
        ("pamir0 alone", host(true, Some(2)), None),
        ("up alone", None, netwall(true, Some(6))),
        (
            "a bridge named pamir0",
            host(false, None),
            netwall(true, Some(6)),
        ),
        (
            "paired elsewhere",
            host(true, Some(9)),
            netwall(true, Some(6)),
        ),
    ] {
        writeln!(told, "{case}: {:?}", pamir0(host, netwall))?;
    }
    assert_snapshot!(told, @"
    neither: Absent
    a pair: Ours
    pamir0 alone: Foreign
    up alone: LoneUp
    a bridge named pamir0: Foreign
    paired elsewhere: Foreign
    ");
    Ok(())
}

/// Under `/`, install plans what systemd does before it makes the relay's user
/// and enables and starts the units, from what systemd reported and the
/// microsecond at which a file each service reads last changed. A first install
/// finds the units not loaded, and reloads. A service is restarted where it
/// runs and a file it reads changed at or after the microsecond it started, as
/// after a run that failed before its restart, but not where the file changed a
/// microsecond before the start, as at install's own restart in the second of
/// its last write. A stopped one is left to the start. A running service whose
/// unit systemd holds stale is restarted too, though it started after the
/// change, since it runs the stale copy. A service running with no start that
/// systemd gave is restarted. containerd's stale drop-in asks for the reload
/// alone. Where install could not ask systemd, it reloads, and restarts every
/// service. The commands restart and start pamird alone first, and the other
/// two only after it. Where one fails, install says what those before it did,
/// which services its restart may have left stopped, and which run on and are
/// still due one.
#[test]
fn plans_the_services() -> Result<(), Box<dyn Error>> {
    let mut plans = String::new();
    let first = plan_services(
        &Shown {
            services: [UnitState {
                running: false,
                started: None,
                stale: true,
            }; 3],
            containerd: UnitState {
                running: true,
                started: Some(1_000),
                stale: false,
            },
        },
        [Some(2_000), Some(2_000), Some(2_000)],
    );
    writeln!(plans, "a first install: {first:?}")?;
    writeln!(plans, "  as commands: {}", plan_commands(&first))?;
    let unasked = plan_services(&Shown::UNASKED, [None; 3]);
    writeln!(plans, "systemd not asked: {unasked:?}")?;
    writeln!(plans, "  as commands: {}", plan_commands(&unasked))?;
    writeln!(
        plans,
        "  pamird's restart failed: {}",
        unasked.stopped_at(Some(1))
    )?;
    writeln!(
        plans,
        "  the other two's restart failed: {}",
        unasked.stopped_at(Some(3))
    )?;
    writeln!(
        plans,
        "  the relay's user was not made: {}",
        unasked.stopped_at(None)
    )?;
    writeln!(
        plans,
        "  their start failed: {}",
        unasked.stopped_at(Some(4))
    )?;
    let since = UnitState {
        running: true,
        started: Some(1_000),
        stale: false,
    };
    writeln!(
        plans,
        "nothing changed since each started: {:?}",
        plan_services(
            &Shown {
                services: [since; 3],
                containerd: since,
            },
            [Some(900), Some(900), Some(900)],
        )
    )?;
    let changed = plan_services(
        &Shown {
            services: [since; 3],
            containerd: since,
        },
        [Some(1_500), Some(1_000), Some(999)],
    );
    writeln!(
        plans,
        "pamird's settings changed after it started, the relay's drop-in at the microsecond it \
         started, and the registry's unit a microsecond before it started: {changed:?}"
    )?;
    writeln!(plans, "  as commands: {}", plan_commands(&changed))?;
    writeln!(
        plans,
        "pamird's unit changed while pamird is stopped, and the registry running with no start: \
         {:?}",
        plan_services(
            &Shown {
                services: [
                    UnitState {
                        running: false,
                        started: None,
                        stale: true,
                    },
                    since,
                    UnitState {
                        started: None,
                        ..since
                    },
                ],
                containerd: since,
            },
            [Some(1_500), Some(900), Some(900)],
        )
    )?;
    let relay = plan_services(
        &Shown {
            services: [
                since,
                UnitState {
                    stale: true,
                    ..since
                },
                since,
            ],
            containerd: since,
        },
        [Some(900), Some(900), Some(900)],
    );
    writeln!(
        plans,
        "the relay's unit stale, the relay restarted since its drop-in changed: {relay:?}"
    )?;
    writeln!(plans, "  as commands: {}", plan_commands(&relay))?;
    writeln!(
        plans,
        "containerd's drop-in stale: {:?}",
        plan_services(
            &Shown {
                services: [since; 3],
                containerd: UnitState {
                    stale: true,
                    ..since
                },
            },
            [Some(900), Some(900), Some(900)],
        )
    )?;
    assert_snapshot!(plans, @"
    a first install: ServicePlan { reload: true, restart: [] }
      as commands: To start the services with the changes, run `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl daemon-reload`, then `systemctl enable --now pamird.service`, then `systemctl enable --now pamir-relay.service pamir-registry.service`. Run each only once the one before it has succeeded: the relay and the registry are told what to hold by a pamird that runs.
    systemd not asked: ServicePlan { reload: true, restart: [Pamird, Relay, Registry] }
      as commands: To start the services with the changes, run `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl daemon-reload`, then `systemctl try-restart pamird.service`, then `systemctl enable --now pamird.service`, then `systemctl try-restart pamir-relay.service pamir-registry.service`, then `systemctl enable --now pamir-relay.service pamir-registry.service`. Run each only once the one before it has succeeded: the relay and the registry are told what to hold by a pamird that runs.
      pamird's restart failed: Reloaded systemd's units. The restart failed, and may have left these stopped: pamird.service. `systemctl status` says. Fix the error, and run install again. Then, unless it says that it restarted them, run `systemctl try-restart pamir-relay.service pamir-registry.service`. They run on with the program and the settings they started from.
      the other two's restart failed: Reloaded systemd's units. Restarted pamird.service. pamird is enabled and running. The restart failed, and may have left these stopped: pamir-relay.service, pamir-registry.service. `systemctl status` says. Fix the error, and run install again.
      the relay's user was not made: Fix the error, and run install again.
      their start failed: Reloaded systemd's units. Restarted pamird.service. pamird is enabled and running. Restarted pamir-relay.service and pamir-registry.service. Fix the error, and run install again.
    nothing changed since each started: ServicePlan { reload: false, restart: [] }
    pamird's settings changed after it started, the relay's drop-in at the microsecond it started, and the registry's unit a microsecond before it started: ServicePlan { reload: false, restart: [Pamird, Relay] }
      as commands: To start the services with the changes, run `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl try-restart pamird.service`, then `systemctl enable --now pamird.service`, then `systemctl try-restart pamir-relay.service`, then `systemctl enable --now pamir-relay.service pamir-registry.service`. Run each only once the one before it has succeeded: the relay and the registry are told what to hold by a pamird that runs.
    pamird's unit changed while pamird is stopped, and the registry running with no start: ServicePlan { reload: true, restart: [Registry] }
    the relay's unit stale, the relay restarted since its drop-in changed: ServicePlan { reload: true, restart: [Relay] }
      as commands: To start the services with the changes, run `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl daemon-reload`, then `systemctl enable --now pamird.service`, then `systemctl try-restart pamir-relay.service`, then `systemctl enable --now pamir-relay.service pamir-registry.service`. Run each only once the one before it has succeeded: the relay and the registry are told what to hold by a pamird that runs.
    containerd's drop-in stale: ServicePlan { reload: true, restart: [] }
    ");
    Ok(())
}

/// Install takes each step of its plan in order, and none after the first that
/// fails, and says how the services then stand. Where all are due, pamird's own
/// restart, its start, and the restart of the other two each fail in turn.
#[test]
fn stops_at_the_step_that_fails() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let plan = plan_services(&Shown::UNASKED, [None; 3]);
    for failing in [
        "nothing",
        "try-restart pamird.service",
        "enable --now pamird.service",
        "try-restart pamir-relay.service pamir-registry.service",
    ] {
        writeln!(seen, "failing: {failing}")?;
        let mut taken = Vec::new();
        let ended = plan.carry_out(|step| {
            taken.push(step.command());
            match step.arguments.join(" ") == failing {
                true => Err("it failed"),
                false => Ok(()),
            }
        });
        writeln!(seen, "  took {}", taken.join(", "))?;
        match ended {
            Ok(said) => writeln!(seen, "  {said}")?,
            Err((error, stands)) => writeln!(seen, "  {error}. {stands}")?,
        }
    }
    assert_snapshot!(seen, @"
    failing: nothing
      took `systemctl daemon-reload`, `systemctl try-restart pamird.service`, `systemctl enable --now pamird.service`, `systemctl try-restart pamir-relay.service pamir-registry.service`, `systemctl enable --now pamir-relay.service pamir-registry.service`
      Reloaded systemd's units. Restarted pamird.service. pamird is enabled and running. Restarted pamir-relay.service and pamir-registry.service. pamir-relay and pamir-registry are enabled and running.
    failing: try-restart pamird.service
      took `systemctl daemon-reload`, `systemctl try-restart pamird.service`
      it failed. Reloaded systemd's units. The restart failed, and may have left these stopped: pamird.service. `systemctl status` says. Fix the error, and run install again. Then, unless it says that it restarted them, run `systemctl try-restart pamir-relay.service pamir-registry.service`. They run on with the program and the settings they started from.
    failing: enable --now pamird.service
      took `systemctl daemon-reload`, `systemctl try-restart pamird.service`, `systemctl enable --now pamird.service`
      it failed. Reloaded systemd's units. Restarted pamird.service. Fix the error, and run install again. Then, unless it says that it restarted them, run `systemctl try-restart pamir-relay.service pamir-registry.service`. They run on with the program and the settings they started from.
    failing: try-restart pamir-relay.service pamir-registry.service
      took `systemctl daemon-reload`, `systemctl try-restart pamird.service`, `systemctl enable --now pamird.service`, `systemctl try-restart pamir-relay.service pamir-registry.service`
      it failed. Reloaded systemd's units. Restarted pamird.service. pamird is enabled and running. The restart failed, and may have left these stopped: pamir-relay.service, pamir-registry.service. `systemctl status` says. Fix the error, and run install again.
    ");
    Ok(())
}

/// Install reads each unit from what `systemctl show` printed, one unit
/// after another with a blank line between: pamird runs, started at a time
/// in UTC, the relay is stopped with a stale unit, the registry's unit is
/// not loaded, and containerd runs, started on a leap day. A unit that
/// systemctl showed nothing of does not run, and is not stale.
#[test]
fn reads_what_systemctl_shows() -> Result<(), Box<dyn Error>> {
    let shown = "MainPID=812\nNeedDaemonReload=no\nLoadState=loaded\n\
                 ExecMainStartTimestamp=Mon 2026-12-07 15:55:00.250000 UTC\n\n\
                 MainPID=0\nNeedDaemonReload=yes\nLoadState=loaded\nExecMainStartTimestamp=\n\n\
                 MainPID=0\nNeedDaemonReload=no\nLoadState=not-found\nExecMainStartTimestamp=\n\n\
                 MainPID=640\nNeedDaemonReload=no\nLoadState=loaded\n\
                 ExecMainStartTimestamp=Thu 2024-02-29 00:00:01.000007 UTC\n";
    let mut read = String::new();
    let units = units_shown(shown);
    for (service, unit) in Service::ALL.into_iter().zip(units.services) {
        writeln!(read, "{service:?}: {unit:?}")?;
    }
    writeln!(read, "containerd: {:?}", units.containerd)?;
    writeln!(
        read,
        "pamird alone shown, the relay: {:?}",
        units_shown("MainPID=812\nNeedDaemonReload=no\nLoadState=loaded\n").services[1]
    )?;
    assert_snapshot!(read, @"
    Pamird: UnitState { running: true, started: Some(1796658900250000), stale: false }
    Relay: UnitState { running: false, started: None, stale: true }
    Registry: UnitState { running: false, started: None, stale: true }
    containerd: UnitState { running: true, started: Some(1709164801000007), stale: false }
    pamird alone shown, the relay: UnitState { running: false, started: None, stale: false }
    ");
    Ok(())
}
