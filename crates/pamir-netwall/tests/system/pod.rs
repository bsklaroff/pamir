use std::{error::Error, fmt::Write, net::UdpSocket, os::fd::AsFd};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    conntrack::{Record, list_records},
    route::{Address, Link, Route, dump_addresses, dump_links, dump_routes, new_address, set_up},
};
use pamir_netwall::{
    BlockNumber, Family, PairNumber, Range, Socket, count_pod_veths, delete_records, end_pod,
    in_namespace, read_device, read_host, start_pod, veth_name,
};

use crate::{ip, new_namespace, nft, other_namespace};

/// A namespace's devices other than loopback, its addresses, and its main
/// table's routes, written out.
fn network() -> Result<String, Box<dyn Error>> {
    let mut socket = Socket::open(Family::Route, 0)?;
    let mut text = String::new();
    for message in socket.dump(&dump_links())? {
        let link = Link::read(&message.message())?.ok_or("not a device")?;
        if link.kind.as_deref() == Some("veth") {
            write!(
                text,
                "{} {}; ",
                link.name,
                if link.up { "up" } else { "down" }
            )?;
        }
    }
    for message in socket.dump(&dump_addresses())? {
        if let Some(address) = Address::read(&message.message())?
            && address.device != 1
        {
            write!(text, "{}/{}; ", address.local, address.length)?;
        }
    }
    for message in socket.dump(&dump_routes())? {
        if let Some(route) = Route::read(&message.message())?
            && route.table == 254
        {
            write!(
                text,
                "route {}/{} via {:?}; ",
                route.destination, route.length, route.vias
            )?;
        }
    }
    Ok(text)
}

/// A pod's start makes its veth, both addresses, and its default route, as the
/// readings install and pamird make see them, and a second start under the
/// same name replaces a veth left behind. Its end removes the veth, and the
/// pod's end with it, and a second end finds nothing to remove. A start into
/// a namespace that already holds `eth0` is refused with that reason, also
/// where a veth of the same name was left in the netwall, and that veth is
/// removed.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn starts_and_ends_a_pods_network() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let netwall = other_namespace()?;
    let pod = other_namespace()?;
    let range = Range::DEFAULT;
    let pair = range.pair(BlockNumber::FIRST, PairNumber::new(0).ok_or("no pair")?);
    let name = veth_name(&"web".parse()?, &"proxy".parse()?);
    start_pod(netwall.as_fd(), pod.as_fd(), &name, pair)?;
    let mut outcomes = String::new();
    writeln!(
        outcomes,
        "netwall: {}",
        in_namespace(netwall.as_fd(), network)??
    )?;
    writeln!(outcomes, "pod: {}", in_namespace(pod.as_fd(), network)??)?;
    let read = in_namespace(netwall.as_fd(), || -> Result<String, Box<dyn Error>> {
        let mut socket = Socket::open(Family::Route, 0)?;
        let listing = read_host(&mut socket)?;
        let device = read_device(&mut socket, &name)?.ok_or("no veth")?;
        // A new namespace holds a device for each tunnel module the machine
        // has loaded, such as `tunl0`, so only loopback and veths are kept.
        let kept = |name: &&String| *name == "lo" || name.starts_with("pmr");
        let devices: Vec<&String> = listing.state.devices.values().filter(kept).collect();
        let down: Vec<&String> = listing
            .down
            .iter()
            .filter_map(|index| listing.state.devices.get(index))
            .filter(kept)
            .collect();
        Ok(format!(
            "devices {devices:?}, down {down:?}; the veth a veth {}, with a peer {}; pods' \
             veths {}",
            device.veth,
            device.peer.is_some(),
            count_pod_veths(&mut socket)?
        ))
    })??;
    writeln!(outcomes, "read in the netwall: {read}")?;
    let second = other_namespace()?;
    start_pod(netwall.as_fd(), second.as_fd(), &name, pair)?;
    writeln!(
        outcomes,
        "again, netwall: {}",
        in_namespace(netwall.as_fd(), network)??
    )?;
    writeln!(
        outcomes,
        "the first pod: {}",
        in_namespace(pod.as_fd(), network)??
    )?;
    writeln!(
        outcomes,
        "ended, with records deleted: {}",
        end_pod(netwall.as_fd(), &name, pair.pod)?
    )?;
    writeln!(
        outcomes,
        "ended, netwall: {}",
        in_namespace(netwall.as_fd(), network)??
    )?;
    writeln!(
        outcomes,
        "ended, the pod: {}",
        in_namespace(second.as_fd(), network)??
    )?;
    writeln!(
        outcomes,
        "ended again, with records deleted: {}",
        end_pod(netwall.as_fd(), &name, pair.pod)?
    )?;
    let taken = other_namespace()?;
    in_namespace(taken.as_fd(), || ip("link add eth0 type dummy"))??;
    let refused = match start_pod(netwall.as_fd(), taken.as_fd(), &name, pair) {
        Ok(()) => "started".to_owned(),
        Err(error) => error.to_string(),
    };
    writeln!(outcomes, "into a namespace that holds eth0: {refused}")?;
    let left = other_namespace()?;
    start_pod(netwall.as_fd(), left.as_fd(), &name, pair)?;
    let refused = match start_pod(netwall.as_fd(), taken.as_fd(), &name, pair) {
        Ok(()) => "started".to_owned(),
        Err(error) => error.to_string(),
    };
    writeln!(
        outcomes,
        "again, with a veth of the name left in the netwall: {refused}; netwall: {}",
        in_namespace(netwall.as_fd(), network)??
    )?;
    assert_snapshot!(outcomes, @r#"
    netwall: pmr78d2b9e1b95e up; 10.250.1.0/31; route 10.250.1.0/31 via []; 
    pod: eth0 up; 10.250.1.1/31; route 0.0.0.0/0 via [10.250.1.0]; route 10.250.1.0/31 via []; 
    read in the netwall: devices ["lo", "pmr78d2b9e1b95e"], down ["lo"]; the veth a veth true, with a peer true; pods' veths 1
    again, netwall: pmr78d2b9e1b95e up; 10.250.1.0/31; route 10.250.1.0/31 via []; 
    the first pod: 
    ended, with records deleted: 0
    ended, netwall: 
    ended, the pod: 
    ended again, with records deleted: 0
    into a namespace that holds eth0: the pod's network namespace already holds eth0
    again, with a veth of the name left in the netwall: the pod's network namespace already holds eth0; netwall:
    "#);
    Ok(())
}

/// The records whose source is an address are listed by the kernel's own
/// filter, and each is deleted, one in a zone of its own among them,
/// leaving the records of another address alone.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn deletes_the_records_of_an_address() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&set_up(1))?;
    socket.ask(&new_address(1, "10.250.1.1".parse()?, 32, None))?;
    socket.ask(&new_address(1, "10.250.1.3".parse()?, 32, None))?;
    nft(
        &["-f", "-"],
        "table inet tracked {\n  chain zoned {\n    type filter hook output priority raw;\n    udp sport 4002 ct zone set 7\n  }\n  chain output {\n    type filter hook output priority 0;\n    ct state new accept\n  }\n}\n",
    )?;
    let server = UdpSocket::bind("10.250.1.3:5300")?;
    for (source, port) in [
        ("10.250.1.1", 4001),
        ("10.250.1.1", 4002),
        ("10.250.1.3", 4003),
    ] {
        UdpSocket::bind((source, port))?.send_to(b"hello", server.local_addr()?)?;
    }
    let count = |address: &str| -> Result<String, Box<dyn Error>> {
        let mut socket = Socket::open(Family::Netfilter, 0)?;
        let mut count = 0;
        let mut zoned = 0;
        for message in socket.dump(&list_records(address.parse()?))? {
            if let Some(record) = Record::read(&message.message())? {
                count += 1;
                zoned += usize::from(record.zone.is_some());
            }
        }
        Ok(format!("{count} ({zoned} in a zone)"))
    };
    let mut outcomes = String::new();
    writeln!(
        outcomes,
        "before: {} of 10.250.1.1, {} of 10.250.1.3",
        count("10.250.1.1")?,
        count("10.250.1.3")?
    )?;
    writeln!(
        outcomes,
        "deleted: {}",
        delete_records("10.250.1.1".parse()?)?
    )?;
    writeln!(
        outcomes,
        "after: {} of 10.250.1.1, {} of 10.250.1.3",
        count("10.250.1.1")?,
        count("10.250.1.3")?
    )?;
    assert_snapshot!(outcomes, @"
    before: 2 (1 in a zone) of 10.250.1.1, 1 (0 in a zone) of 10.250.1.3
    deleted: 2
    after: 0 (0 in a zone) of 10.250.1.1, 1 (0 in a zone) of 10.250.1.3
    ");
    Ok(())
}
