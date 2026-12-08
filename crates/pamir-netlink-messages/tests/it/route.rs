use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    Message, Request,
    kernel::{IFLA_IFNAME, RTA_MULTIPATH, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, RTM_NEWRULE},
    messages,
    route::{
        Address, DeviceRoute, Link, NewRoute, Route, Rule, delete_address, delete_link,
        delete_route, delete_rule, dump_addresses, dump_links, dump_routes, dump_rules, get_link,
        new_address, new_device_route, new_route, new_rule, new_veth, set_up,
    },
};

use crate::{hex, recorded};

/// Each request the netwall and netshim send, and a route by loopback with a
/// source that nothing sends yet, as the bytes the socket sends with sequence
/// number 1.
#[test]
fn builds_each_request() -> Result<(), Box<dyn Error>> {
    let link = NewRoute {
        destination: "10.250.0.0".parse()?,
        length: 16,
        gateway: "10.250.0.2".parse()?,
        device: 6,
        source: None,
    };
    let pod = NewRoute {
        destination: "0.0.0.0".parse()?,
        length: 0,
        gateway: "10.250.1.0".parse()?,
        device: 2,
        source: Some("10.250.1.1".parse()?),
    };
    let loopback = DeviceRoute {
        destination: "0.0.0.0".parse()?,
        length: 0,
        device: 1,
        source: None,
    };
    let loopback_with_source = DeviceRoute {
        source: Some("240.0.0.0".parse()?),
        ..loopback
    };
    let mut built = String::new();
    for (name, request) in [
        ("dump_links", dump_links()),
        ("get_link pamir0", get_link("pamir0")),
        (
            "new_veth up, pamir0 in the namespace of descriptor 9",
            new_veth("up", "pamir0", 9),
        ),
        ("set_up 6", set_up(6)),
        ("delete_link 6", delete_link(6)),
        ("dump_addresses", dump_addresses()),
        (
            "new_address 1 10.250.0.1/32",
            new_address(1, "10.250.0.1".parse()?, 32, None),
        ),
        (
            "new_address 3 45.2.2.2 peer 45.2.2.1/32",
            new_address(3, "45.2.2.2".parse()?, 32, Some("45.2.2.1".parse()?)),
        ),
        (
            "delete_address 1 10.251.0.1/32",
            delete_address(1, "10.251.0.1".parse()?, "10.251.0.1".parse()?, 32),
        ),
        (
            "delete_address 1 10.9.9.9 peer 10.9.9.10/32",
            delete_address(1, "10.9.9.9".parse()?, "10.9.9.10".parse()?, 32),
        ),
        ("dump_routes", dump_routes()),
        ("new_route the range by pamir0", new_route(&link)),
        ("delete_route the range by pamir0", delete_route(&link)),
        (
            "new_route a pod's default, with its source",
            new_route(&pod),
        ),
        (
            "new_device_route a default by loopback",
            new_device_route(&loopback),
        ),
        (
            "new_device_route a default by loopback, with its source",
            new_device_route(&loopback_with_source),
        ),
        ("dump_rules", dump_rules()),
        (
            "new_rule 10.250.0.0/16 at 1000",
            new_rule("10.250.0.0".parse()?, 16, 1000),
        ),
        (
            "delete_rule 10.250.0.0/16 at 1000",
            delete_rule("10.250.0.0".parse()?, 16, 1000),
        ),
    ] {
        writeln!(built, "{name}:\n{}", hex(&request.bytes(1)?))?;
    }
    assert_snapshot!(built, @"
    dump_links:
    20 00 00 00 12 00 01 03 01 00 00 00 00 00 00 00
    00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00

    get_link pamir0:
    2c 00 00 00 12 00 01 00 01 00 00 00 00 00 00 00
    00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
    0b 00 03 00 70 61 6d 69 72 30 00 00

    new_veth up, pamir0 in the namespace of descriptor 9:
    64 00 00 00 10 00 05 06 01 00 00 00 00 00 00 00
    00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
    07 00 03 00 75 70 00 00 3c 00 12 80 09 00 01 00
    76 65 74 68 00 00 00 00 2c 00 02 80 28 00 01 80
    00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
    0b 00 03 00 70 61 6d 69 72 30 00 00 08 00 1c 00
    09 00 00 00

    set_up 6:
    20 00 00 00 10 00 05 00 01 00 00 00 00 00 00 00
    00 00 00 00 06 00 00 00 01 00 00 00 01 00 00 00

    delete_link 6:
    20 00 00 00 11 00 05 00 01 00 00 00 00 00 00 00
    00 00 00 00 06 00 00 00 00 00 00 00 00 00 00 00

    dump_addresses:
    18 00 00 00 16 00 01 03 01 00 00 00 00 00 00 00
    02 00 00 00 00 00 00 00

    new_address 1 10.250.0.1/32:
    28 00 00 00 14 00 05 05 01 00 00 00 00 00 00 00
    02 20 00 00 01 00 00 00 08 00 02 00 0a fa 00 01
    08 00 01 00 0a fa 00 01

    new_address 3 45.2.2.2 peer 45.2.2.1/32:
    28 00 00 00 14 00 05 05 01 00 00 00 00 00 00 00
    02 20 00 00 03 00 00 00 08 00 02 00 2d 02 02 02
    08 00 01 00 2d 02 02 01

    delete_address 1 10.251.0.1/32:
    28 00 00 00 15 00 05 00 01 00 00 00 00 00 00 00
    02 20 00 00 01 00 00 00 08 00 02 00 0a fb 00 01
    08 00 01 00 0a fb 00 01

    delete_address 1 10.9.9.9 peer 10.9.9.10/32:
    28 00 00 00 15 00 05 00 01 00 00 00 00 00 00 00
    02 20 00 00 01 00 00 00 08 00 02 00 0a 09 09 09
    08 00 01 00 0a 09 09 0a

    dump_routes:
    1c 00 00 00 1a 00 01 03 01 00 00 00 00 00 00 00
    02 00 00 00 00 00 00 00 00 00 00 00

    new_route the range by pamir0:
    34 00 00 00 18 00 05 05 01 00 00 00 00 00 00 00
    02 10 00 00 fe 04 00 01 00 00 00 00 08 00 01 00
    0a fa 00 00 08 00 05 00 0a fa 00 02 08 00 04 00
    06 00 00 00

    delete_route the range by pamir0:
    34 00 00 00 19 00 05 00 01 00 00 00 00 00 00 00
    02 10 00 00 fe 04 00 01 00 00 00 00 08 00 01 00
    0a fa 00 00 08 00 05 00 0a fa 00 02 08 00 04 00
    06 00 00 00

    new_route a pod's default, with its source:
    3c 00 00 00 18 00 05 05 01 00 00 00 00 00 00 00
    02 00 00 00 fe 04 00 01 00 00 00 00 08 00 01 00
    00 00 00 00 08 00 05 00 0a fa 01 00 08 00 04 00
    02 00 00 00 08 00 07 00 0a fa 01 01

    new_device_route a default by loopback:
    2c 00 00 00 18 00 05 05 01 00 00 00 00 00 00 00
    02 00 00 00 fe 04 fd 01 00 00 00 00 08 00 01 00
    00 00 00 00 08 00 04 00 01 00 00 00

    new_device_route a default by loopback, with its source:
    34 00 00 00 18 00 05 05 01 00 00 00 00 00 00 00
    02 00 00 00 fe 04 fd 01 00 00 00 00 08 00 01 00
    00 00 00 00 08 00 04 00 01 00 00 00 08 00 07 00
    f0 00 00 00

    dump_rules:
    1c 00 00 00 22 00 01 03 01 00 00 00 00 00 00 00
    02 00 00 00 00 00 00 00 00 00 00 00

    new_rule 10.250.0.0/16 at 1000:
    34 00 00 00 20 00 05 06 01 00 00 00 00 00 00 00
    02 10 00 00 fe 00 00 01 00 00 00 00 08 00 01 00
    0a fa 00 00 08 00 06 00 e8 03 00 00 05 00 15 00
    93 00 00 00

    delete_rule 10.250.0.0/16 at 1000:
    34 00 00 00 21 00 05 00 01 00 00 00 00 00 00 00
    02 10 00 00 fe 00 00 01 00 00 00 00 08 00 01 00
    0a fa 00 00 08 00 06 00 e8 03 00 00 05 00 15 00
    93 00 00 00
    ");
    Ok(())
}

/// The kernel's cached exception to a route reads as no route. The
/// exception is a `/32` marked `RTM_F_CLONED`.
#[test]
fn reads_no_cached_route() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for bytes in recorded(include_str!("recorded/cached-route.hex"))? {
        for message in messages(&bytes) {
            let message = message?;
            let flags = u32::from_ne_bytes(message.body.get(8..12).ok_or("short")?.try_into()?);
            writeln!(
                read,
                "cached route: type {}, length {}, flags {flags:#x}: {:?}",
                message.kind,
                message.body.get(1).ok_or("short")?,
                Route::read(&message)?
            )?;
        }
    }
    assert_snapshot!(read, @"cached route: type 24, length 32, flags 0x200: None");
    Ok(())
}

/// A bridge's messages about one of its ports read as no device. They carry
/// the bridge's family, 7, and the device's own messages, of family 0,
/// still read.
#[test]
fn reads_no_bridge_port() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for bytes in recorded(include_str!("recorded/bridge-port.hex"))? {
        for message in messages(&bytes) {
            let message = message?;
            writeln!(
                read,
                "device message: type {}, family {}: {:?}",
                message.kind,
                message.body.first().ok_or("short")?,
                Link::read(&message)?.map(|link| link.name)
            )?;
        }
    }
    assert_snapshot!(read, @r#"
    device message: type 16, family 0: Some("va")
    device message: type 16, family 0: Some("va")
    device message: type 16, family 7: None
    device message: type 16, family 0: Some("br0")
    device message: type 16, family 0: Some("br0")
    device message: type 16, family 0: Some("va")
    device message: type 16, family 7: None
    device message: type 17, family 7: None
    device message: type 16, family 0: Some("va")
    device message: type 16, family 0: Some("br0")
    device message: type 16, family 0: Some("br0")
    "#);
    Ok(())
}

/// A device's name that is not UTF-8 reads with the replacement character,
/// and one with no zero byte reads whole, so one odd name fails no reading.
/// A route whose path gives a length shorter than a path's header is
/// refused. A reader handed a message of another kind reads it as none.
#[test]
fn reads_odd_names_paths_and_kinds() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for (case, name) in [
        ("a name that is not UTF-8", &b"a\xffb\0"[..]),
        ("a name with no zero byte", &b"abc"[..]),
    ] {
        let mut request = Request::new(RTM_NEWLINK, 0, &[0; 16]);
        request.attribute(IFLA_IFNAME, name);
        let bytes = request.bytes(1)?;
        let message = messages(&bytes).next().ok_or("no message")??;
        writeln!(
            read,
            "{case}: {:?}",
            Link::read(&message)?.map(|link| link.name)
        )?;
    }
    let mut short_path = Request::new(RTM_NEWROUTE, 0, &[2, 24, 0, 0, 254, 0, 0, 1, 0, 0, 0, 0]);
    short_path.attribute(RTA_MULTIPATH, &[4, 0, 0, 0, 0, 0, 0, 0]);
    let bytes = short_path.bytes(1)?;
    let message = messages(&bytes).next().ok_or("no message")??;
    writeln!(
        read,
        "a path shorter than its header: {:?}",
        Route::read(&message)
    )?;
    let address = Message {
        kind: RTM_NEWADDR,
        ..message
    };
    writeln!(
        read,
        "an address's message, read as a route, a device, and a rule: {:?}, {:?}, {:?}",
        Route::read(&address)?,
        Link::read(&address)?,
        Rule::read(&address)?
    )?;
    assert_snapshot!(read, @r#"
    a name that is not UTF-8: Some("a�b")
    a name with no zero byte: Some("abc")
    a path shorter than its header: Err(Length("a path"))
    an address's message, read as a route, a device, and a rule: None, None, None
    "#);
    Ok(())
}

/// The kernel's dump of rules that look like the pods' return rule: the pods'
/// return rule, marked with its protocol, a copy with no protocol, and
/// lookalikes that match on a protocol, users, a port, a source, an incoming
/// device, a mark, or a type of service, refuse answers by their length, or
/// prohibit. The kernel marks a rule's type of service in its header alone.
/// After a flush, an inverted rule stands alone. Only rules that do nothing but
/// look their destination up are plain, and only the pods' return rule has
/// protocol 147.
#[test]
fn tells_pods_return_rule_from_lookalikes() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for bytes in recorded(include_str!("recorded/lookalike-rules.hex"))? {
        for message in messages(&bytes) {
            let message = message?;
            if message.kind == RTM_NEWRULE
                && let Some(rule) = Rule::read(&message)?
            {
                writeln!(read, "{rule:?}")?;
            }
        }
    }
    assert_snapshot!(read, @"
    Rule { priority: 0, destination: None, table: 255, plain: true, protocol: 2 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: true, protocol: 147 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: true, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 0, plain: false, protocol: 0 }
    Rule { priority: 32766, destination: None, table: 254, plain: true, protocol: 2 }
    Rule { priority: 32767, destination: None, table: 253, plain: true, protocol: 2 }
    Rule { priority: 0, destination: None, table: 255, plain: true, protocol: 2 }
    Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: false, protocol: 0 }
    ");
    Ok(())
}

/// The kernel's answers about devices, addresses, routes, and rules, read from
/// a namespace that held a veth, an address with a peer, a route of two paths
/// in table 52, a route on the link, routes through an IPv6 gateway, a route
/// with a type of service and a metric in a table above 255, blackhole,
/// unreachable, prohibit, and throw routes, a rule that looks that table up,
/// and a rule at priority 1,000 that looks the range up in the main table, with
/// no protocol. A gateway of another family gives no IPv4 address, so such a
/// route reads as one on the link.
#[test]
fn reads_the_kernels_devices_addresses_routes_and_rules() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    for (name, recording) in [
        ("link", include_str!("recorded/link.hex")),
        ("addresses", include_str!("recorded/addresses.hex")),
        ("routes", include_str!("recorded/routes.hex")),
        ("rules", include_str!("recorded/rules.hex")),
    ] {
        writeln!(read, "{name}:")?;
        for bytes in recorded(recording)? {
            for message in messages(&bytes) {
                let message = message?;
                match message.kind {
                    RTM_NEWLINK => writeln!(read, "  {:?}", Link::read(&message)?)?,
                    RTM_NEWADDR => writeln!(read, "  {:?}", Address::read(&message)?)?,
                    RTM_NEWROUTE => writeln!(read, "  {:?}", Route::read(&message)?)?,
                    RTM_NEWRULE => writeln!(read, "  {:?}", Rule::read(&message)?)?,
                    _ => writeln!(read, "  {:?}", message.answer()?)?,
                }
            }
        }
    }
    assert_snapshot!(read, @r#"
    link:
      Some(Link { index: 4, name: "va", up: true, running: true, kind: Some("veth"), peer: Some(3) })
    addresses:
      Some(Address { device: 1, length: 8, local: 127.0.0.1, address: 127.0.0.1 })
      Some(Address { device: 4, length: 31, local: 10.250.0.2, address: 10.250.0.2 })
      Some(Address { device: 6, length: 32, local: 45.2.2.2, address: 45.2.2.1 })
      Some(Done)
    routes:
      Some(Route { table: 52, destination: 10.9.1.0, length: 24, kind: 1, devices: [4, 6], vias: [] })
      Some(Route { table: 52, destination: 45.14.0.0, length: 24, kind: 9, devices: [], vias: [] })
      Some(Route { table: 52, destination: 104.16.0.0, length: 24, kind: 1, devices: [4, 6], vias: [10.250.0.3] })
      Some(Route { table: 70000, destination: 45.10.0.0, length: 24, kind: 1, devices: [6], vias: [] })
      Some(Route { table: 254, destination: 10.9.0.0, length: 24, kind: 1, devices: [4], vias: [] })
      Some(Route { table: 254, destination: 10.250.0.0, length: 16, kind: 1, devices: [4], vias: [10.250.0.3] })
      Some(Route { table: 254, destination: 10.250.0.2, length: 31, kind: 1, devices: [4], vias: [] })
      Some(Route { table: 254, destination: 10.250.10.0, length: 24, kind: 9, devices: [], vias: [] })
      Some(Route { table: 254, destination: 45.2.2.1, length: 32, kind: 1, devices: [6], vias: [] })
      Some(Route { table: 254, destination: 45.9.0.0, length: 24, kind: 1, devices: [6], vias: [] })
      Some(Route { table: 254, destination: 45.11.0.0, length: 24, kind: 6, devices: [], vias: [] })
      Some(Route { table: 254, destination: 45.12.0.0, length: 24, kind: 7, devices: [], vias: [] })
      Some(Route { table: 254, destination: 45.13.0.0, length: 24, kind: 8, devices: [], vias: [] })
      Some(Route { table: 255, destination: 10.250.0.2, length: 32, kind: 2, devices: [4], vias: [] })
      Some(Route { table: 255, destination: 45.2.2.2, length: 32, kind: 2, devices: [6], vias: [] })
      Some(Route { table: 255, destination: 127.0.0.0, length: 8, kind: 2, devices: [1], vias: [] })
      Some(Route { table: 255, destination: 127.0.0.1, length: 32, kind: 2, devices: [1], vias: [] })
      Some(Route { table: 255, destination: 127.255.255.255, length: 32, kind: 3, devices: [1], vias: [] })
      Some(Done)
    rules:
      Some(Rule { priority: 0, destination: None, table: 255, plain: true, protocol: 2 })
      Some(Rule { priority: 1000, destination: Some((10.250.0.0, 16)), table: 254, plain: true, protocol: 0 })
      Some(Rule { priority: 2000, destination: Some((45.10.0.0, 24)), table: 70000, plain: true, protocol: 0 })
      Some(Rule { priority: 32766, destination: None, table: 254, plain: true, protocol: 2 })
      Some(Rule { priority: 32767, destination: None, table: 253, plain: true, protocol: 2 })
      Some(Done)
    "#);
    Ok(())
}
