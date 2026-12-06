use std::{
    collections::BTreeMap,
    error::Error,
    fmt::Write,
    fs,
    net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket},
    os::fd::{AsFd, AsRawFd, OwnedFd},
};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    Answer, Message, ReadError, Request, attributes,
    conntrack::{Record, list_records},
    kernel::{
        AF_INET, IFA_ADDRESS, IFA_LOCAL, NFNLGRP_NFTABLES, NLM_F_ACK, NLM_F_CREATE, NLM_F_EXCL,
        NLM_F_REPLACE, NLM_F_REQUEST, RTA_DST, RTM_F_CLONED, RTM_NEWADDR, RTM_NEWLINK,
        RTM_NEWROUTE, RTM_NEWRULE, RTMGRP_IPV4_IFADDR, RTMGRP_LINK,
    },
    messages,
    nftables::{Event, get_generation, read_event, read_generation},
    route::{
        Address, Link, NewRoute, Route, Rule, delete_address, delete_link, delete_route,
        delete_rule, dump_addresses, dump_links, dump_routes, dump_rules, get_link, new_address,
        new_route, new_rule, new_veth, set_up,
    },
};
use pamir_netwall::{Family, NetlinkError, Received, Socket, in_namespace, read_host};
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
    net::{
        AddressFamily, SocketType, bind, connect, socket as socket_of,
        sockopt::set_socket_recv_buffer_size,
    },
};

use crate::{ip, new_namespace, nft, other_namespace, recorded, wait_until_running};

/// The devices, the addresses, the main table's routes, and the rules that
/// a socket's namespace holds, written out by name. A new namespace holds a
/// device for each tunnel module the machine has loaded, such as `tunl0`,
/// and only loopback and the test's own devices are written.
fn state(socket: &mut Socket) -> Result<String, Box<dyn Error>> {
    let mut text = String::new();
    for message in socket.dump(&dump_links())? {
        let link = Link::read(&message.message())?.ok_or("not a device")?;
        if link.name != "lo" && link.kind.as_deref() != Some("veth") {
            continue;
        }
        writeln!(
            text,
            "device {} {}{}",
            link.name,
            if link.up { "up" } else { "down" },
            link.kind.map(|kind| format!(" {kind}")).unwrap_or_default()
        )?;
    }
    for message in socket.dump(&dump_addresses())? {
        if let Some(address) = Address::read(&message.message())? {
            writeln!(
                text,
                "address {} {}/{}",
                address.local, address.address, address.length
            )?;
        }
    }
    for message in socket.dump(&dump_routes())? {
        if let Some(route) = Route::read(&message.message())?
            && route.table == 254
        {
            writeln!(
                text,
                "route {}/{} via {:?}",
                route.destination, route.length, route.vias
            )?;
        }
    }
    for message in socket.dump(&dump_rules())? {
        if let Some(rule) = Rule::read(&message.message())? {
            writeln!(
                text,
                "rule {} {:?} table {}",
                rule.priority, rule.destination, rule.table
            )?;
        }
    }
    Ok(text)
}

/// The index of the device named `name`.
fn index(socket: &mut Socket, name: &str) -> Result<u32, Box<dyn Error>> {
    let message = socket.get(&get_link(name))?;
    Ok(Link::read(&message.message())?.ok_or("not a device")?.index)
}

/// Each message pamird sends has its effect on the kernel: a veth whose other
/// end is made in a second namespace, a device set up, an address, the pods'
/// return route, and the pods' return rule; and each removal undoes its own. An
/// address added again with another length and then removed by that length
/// leaves the address added first.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn each_netlink_message_has_its_effect() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let other: OwnedFd = other_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    let descriptor = u32::try_from(other.as_raw_fd())?;
    socket.ask(&new_veth("up", "pamir0", descriptor))?;
    let up = index(&mut socket, "up")?;
    socket.ask(&set_up(up))?;
    socket.ask(&new_address(up, "10.250.0.2".parse()?, 31, None))?;
    socket.ask(&new_address(up, "10.250.0.2".parse()?, 31, None))?;
    let route = NewRoute {
        destination: "10.250.0.0".parse()?,
        length: 16,
        gateway: "10.250.0.3".parse()?,
        device: up,
        source: None,
    };
    socket.ask(&new_route(&route))?;
    socket.ask(&new_rule("10.250.0.0".parse()?, 16, 1000))?;
    let made = state(&mut socket)?;
    let twice = socket.ask(&new_rule("10.250.0.0".parse()?, 16, 1000));
    socket.ask(&new_address(up, "10.250.0.2".parse()?, 32, None))?;
    socket.ask(&delete_address(
        up,
        "10.250.0.2".parse()?,
        "10.250.0.2".parse()?,
        32,
    ))?;
    let one_length = state(&mut socket)?;

    socket.ask(&delete_rule("10.250.0.0".parse()?, 16, 1000))?;
    socket.ask(&delete_route(&route))?;
    socket.ask(&delete_address(
        up,
        "10.250.0.2".parse()?,
        "10.250.0.2".parse()?,
        31,
    ))?;
    let unmade = state(&mut socket)?;
    socket.ask(&delete_link(up))?;
    let removed = state(&mut socket)?;
    let gone = socket.ask(&delete_link(up));
    assert_snapshot!(
        format!(
            "made:\n{made}rule again: {twice:?}\n\nthe address added with /32 and removed \
             by its length:\n{one_length}\nunmade:\n{unmade}\nremoved:\n{removed}device again: \
             {gone:?}\n"
        ),
        @r#"
    made:
    device lo down
    device up up veth
    address 10.250.0.2 10.250.0.2/31
    route 10.250.0.0/16 via [10.250.0.3]
    route 10.250.0.2/31 via []
    rule 0 None table 255
    rule 1000 Some((10.250.0.0, 16)) table 254
    rule 32766 None table 254
    rule 32767 None table 253
    rule again: Err(Kernel(Os { code: 17, kind: AlreadyExists, message: "File exists" }))

    the address added with /32 and removed by its length:
    device lo down
    device up up veth
    address 10.250.0.2 10.250.0.2/31
    route 10.250.0.0/16 via [10.250.0.3]
    route 10.250.0.2/31 via []
    rule 0 None table 255
    rule 1000 Some((10.250.0.0, 16)) table 254
    rule 32766 None table 254
    rule 32767 None table 253

    unmade:
    device lo down
    device up up veth
    rule 0 None table 255
    rule 32766 None table 254
    rule 32767 None table 253

    removed:
    device lo down
    rule 0 None table 255
    rule 32766 None table 254
    rule 32767 None table 253
    device again: Err(Kernel(Os { code: 19, kind: Uncategorized, message: "No such device" }))
    "#
    );
    Ok(())
}

/// A listener whose buffer overflows reports the loss, and discards what
/// was still queued, so the next take finds nothing. The kernel's smallest
/// buffer holds a few address events, and 200 addresses overflow it.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_listener_reports_lost_events() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let mut listener = Socket::open(Family::Route, RTMGRP_IPV4_IFADDR)?;
    set_socket_recv_buffer_size(&listener, 1)?;
    let mut socket = Socket::open(Family::Route, 0)?;
    for last in 1..=200 {
        socket.ask(&new_address(1, Ipv4Addr::new(10, 1, 0, last), 32, None))?;
    }
    let first = listener.receive_queued()?;
    let next = listener.receive_queued()?;
    assert_snapshot!(format!("{first:?}, then {next:?}"), @"Lost, then Messages([])");
    Ok(())
}

/// A cached exception's kind, family, length, table, and destination, or
/// none for a message that is no cached exception.
fn cached(kind: u16, body: &[u8]) -> Option<String> {
    let flags = u32::from_ne_bytes(body.get(8..12)?.try_into().ok()?);
    if flags & RTM_F_CLONED == 0 {
        return None;
    }
    let destination = attributes(body.get(12..)?)
        .filter_map(Result::ok)
        .find(|attribute| attribute.kind == RTA_DST)
        .map(|attribute| attribute.value.to_vec());
    Some(format!(
        "type {kind} family {} length {} table {} destination {destination:?}",
        body[0], body[1], body[4]
    ))
}

/// A dump of routes holds the kernel's cached exceptions beside the routes,
/// and a reading of the host leaves them out. A router between the test's
/// namespace and a far one forwards to a link with an MTU of 1,300, and
/// answers a larger datagram with ICMP's "fragmentation needed". The test's
/// namespace then caches the far address's MTU as a `/32` exception. No
/// event tells of the exception, and it expires by itself. Read as a route,
/// it would put the far address in `routed` where its device is no uplink.
/// The recorded exception that the readers' own tests read is the kernel's
/// now.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_reading_leaves_cached_routes_out() -> Result<(), Box<dyn Error>> {
    let host = new_namespace()?;
    let router = other_namespace()?;
    let far = other_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&new_veth(
        "near",
        "back",
        u32::try_from(router.as_raw_fd())?,
    ))?;
    let near = index(&mut socket, "near")?;
    socket.ask(&new_address(near, "10.9.8.1".parse()?, 24, None))?;
    socket.ask(&set_up(near))?;
    let far_descriptor = u32::try_from(far.as_raw_fd())?;
    in_namespace(router.as_fd(), || -> Result<(), Box<dyn Error>> {
        fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
        let mut socket = Socket::open(Family::Route, 0)?;
        let back = index(&mut socket, "back")?;
        socket.ask(&new_address(back, "10.9.8.2".parse()?, 24, None))?;
        socket.ask(&set_up(back))?;
        socket.ask(&new_veth("narrow", "end", far_descriptor))?;
        ip("link set narrow mtu 1300")?;
        let narrow = index(&mut socket, "narrow")?;
        socket.ask(&new_address(narrow, "10.9.9.1".parse()?, 24, None))?;
        socket.ask(&set_up(narrow))?;
        Ok(())
    })??;
    in_namespace(far.as_fd(), || -> Result<(), Box<dyn Error>> {
        let mut socket = Socket::open(Family::Route, 0)?;
        let end = index(&mut socket, "end")?;
        socket.ask(&new_address(end, "10.9.9.2".parse()?, 24, None))?;
        socket.ask(&set_up(end))?;
        Ok(())
    })??;
    socket.ask(&new_route(&NewRoute {
        destination: "10.9.9.0".parse()?,
        length: 24,
        gateway: "10.9.8.2".parse()?,
        device: near,
        source: None,
    }))?;
    wait_until_running(host.as_fd(), "near")?;
    wait_until_running(router.as_fd(), "back")?;
    wait_until_running(router.as_fd(), "narrow")?;
    // A connected socket learns of the ICMP message as an error of its own,
    // once the exception is in place.
    let sender = UdpSocket::bind("10.9.8.1:0")?;
    sender.connect("10.9.9.2:9")?;
    sender.send(&[0; 1400])?;
    poll(&mut [PollFd::new(&sender, PollFlags::IN)], None)?;
    let taught = sender.take_error()?;
    let live: Vec<String> = socket
        .dump(&dump_routes())?
        .iter()
        .filter_map(|message| cached(message.kind, &message.body))
        .collect();
    let recorded: Vec<String> = recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/cached-route.hex"
    ))?
    .iter()
    .filter_map(|(kind, body)| cached(*kind, body))
    .collect();
    assert_eq!(live, recorded);
    let cached = live.len();
    let read: Vec<String> = read_host(&mut socket)?
        .state
        .routes
        .iter()
        .map(|route| route.destination.to_string())
        .collect();
    assert_snapshot!(
        format!("taught: {taught:?}\ncached exceptions in the dump: {cached}\nroutes read: {read:?}"),
        @r#"
    taught: Some(Os { code: 90, kind: Uncategorized, message: "Message too long" })
    cached exceptions in the dump: 1
    routes read: ["10.9.8.0/24", "10.9.9.0/24"]
    "#
    );
    Ok(())
}

/// A bridge's messages about a port are no device's: a device that joins a
/// bridge and leaves it gets messages of the bridge's family, one of them an
/// `RTM_DELLINK` while the device stays, and only the device's own messages
/// read as a device. The recorded messages that the readers' own tests read
/// are the kernel's now, in the kernel's order.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_bridge_ports_messages_are_no_devices() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    ip("link add name va type veth peer name vb")?;
    ip("link add name br0 type bridge")?;
    let mut listener = Socket::open(Family::Route, RTMGRP_LINK)?;
    ip("link set va master br0")?;
    ip("link set va nomaster")?;
    let found = match listener.receive_queued()? {
        Received::Messages(found) => found,
        Received::Lost => return Err("events were lost".into()),
    };
    let shown = |kind: u16, body: &[u8]| -> Result<String, Box<dyn Error>> {
        let message = Message {
            kind,
            flags: 0,
            sequence: 0,
            body,
        };
        let family = body.first().copied().ok_or("no family")?;
        let device = Link::read(&message)?.map(|link| link.name);
        Ok(format!("type {kind} family {family}: {device:?}"))
    };
    let mut read = Vec::new();
    for message in &found {
        read.push(shown(message.kind, &message.body)?);
    }
    let mut recorded = Vec::new();
    for (kind, body) in recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/bridge-port.hex"
    ))? {
        recorded.push(shown(kind, &body)?);
    }
    assert_eq!(read, recorded);
    Ok(())
}

/// The rules a socket's namespace holds, as `Rule::read` reads them.
fn rules(socket: &mut Socket) -> Result<Vec<Rule>, Box<dyn Error>> {
    let mut found = Vec::new();
    for message in socket.dump(&dump_rules())? {
        if let Some(rule) = Rule::read(&message.message())? {
            found.push(rule);
        }
    }
    Ok(found)
}

/// The recorded rules that look like the pods' return rule are the kernel's
/// rules now: the pods' return rule, made here by `new_rule`, a copy with no
/// protocol, and lookalikes that match on something more, refuse some answers,
/// or take another action. The kernel takes an inverted rule for the copy with
/// no protocol and refuses it next to that copy, so the inverted rule stands
/// alone after a flush. A delete names pamird's protocol, and leaves a
/// lookalike ahead of the pods' return rule alone.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn the_lookalike_rules_recording_is_what_the_kernel_says() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&new_rule("10.250.0.0".parse()?, 16, 1000))?;
    ip("rule add to 10.250.0.0/16 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 ipproto tcp lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 uidrange 1000-2000 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 dport 80 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 from 10.1.0.0/16 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 iif lo lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 fwmark 1 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 tos 0x10 lookup main pref 1000")?;
    ip("rule add to 10.250.0.0/16 lookup main suppress_prefixlength 8 pref 1000")?;
    ip("rule add to 10.250.0.0/16 prohibit pref 1000")?;
    let mut live = rules(&mut socket)?;
    ip("rule flush")?;
    ip("rule add not to 10.250.0.0/16 lookup main pref 1000")?;
    live.extend(rules(&mut socket)?);
    let mut recorded = Vec::new();
    for (kind, body) in recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/lookalike-rules.hex"
    ))? {
        let message = Message {
            kind,
            flags: 0,
            sequence: 0,
            body: &body,
        };
        if kind == RTM_NEWRULE
            && let Some(rule) = Rule::read(&message)?
        {
            recorded.push(rule);
        }
    }
    assert_eq!(live, recorded);

    ip("rule flush")?;
    ip("rule add to 10.250.0.0/16 ipproto tcp lookup main pref 1000")?;
    socket.ask(&new_rule("10.250.0.0".parse()?, 16, 1000))?;
    socket.ask(&delete_rule("10.250.0.0".parse()?, 16, 1000))?;
    let left: Vec<String> = rules(&mut socket)?
        .iter()
        .filter(|rule| rule.priority == 1000)
        .map(|rule| format!("plain {}, protocol {}", rule.plain, rule.protocol))
        .collect();
    assert_snapshot!(left.join("\n"), @"plain false, protocol 0");
    Ok(())
}

/// Each value read from a list of messages, written out with each device
/// named, by `names`, in place of its index: an index depends on the tunnel
/// modules a machine has loaded, since each makes a device in every
/// namespace.
fn read_all(
    messages_of: &[(u16, Vec<u8>)],
    names: &BTreeMap<u32, String>,
) -> Result<String, Box<dyn Error>> {
    let name = |index: u32| {
        names
            .get(&index)
            .cloned()
            .unwrap_or_else(|| format!("#{index}"))
    };
    let mut text = String::new();
    for (kind, body) in messages_of {
        let message = Message {
            kind: *kind,
            flags: 0,
            sequence: 0,
            body,
        };
        match *kind {
            RTM_NEWLINK => {
                let link = Link::read(&message)?.ok_or("not a device")?;
                writeln!(
                    text,
                    "link {} up {} running {} kind {:?} peer {:?}",
                    link.name,
                    link.up,
                    link.running,
                    link.kind,
                    link.peer.map(name)
                )?;
            }
            RTM_NEWADDR => {
                if let Some(address) = Address::read(&message)? {
                    writeln!(
                        text,
                        "address {} {} {}/{}",
                        name(address.device),
                        address.local,
                        address.address,
                        address.length
                    )?;
                }
            }
            RTM_NEWROUTE => {
                if let Some(route) = Route::read(&message)? {
                    let devices: Vec<String> =
                        route.devices.iter().map(|index| name(*index)).collect();
                    writeln!(
                        text,
                        "route table {} {}/{} kind {} by {devices:?} via {:?}",
                        route.table, route.destination, route.length, route.kind, route.vias
                    )?;
                }
            }
            RTM_NEWRULE => writeln!(text, "{:?}", Rule::read(&message)?)?,
            _ => {}
        }
    }
    Ok(text)
}

/// Netlink messages, each its kind and its body.
type Messages = Vec<(u16, Vec<u8>)>;

/// The messages of a recording's lines.
fn recorded_messages(recording: &str) -> Result<Messages, Box<dyn Error>> {
    let mut found = Vec::new();
    for bytes in recorded(recording)? {
        for message in messages(&bytes) {
            let message = message?;
            found.push((message.kind, message.body.to_vec()));
        }
    }
    Ok(found)
}

/// The answers that `pamir-netlink-messages` reads from its recordings of
/// the route family are the answers the kernel gives now. The namespace is
/// made again as the recording's was, and every value read from the
/// kernel's answers equals the value read from the recording, each device
/// by its name. The namespace the recordings came from numbered `lo` 1,
/// `tunl0` 2, `vb` 3, `va` 4, `vd` 5, and `vc` 6.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn the_route_recordings_are_what_the_kernel_says() -> Result<(), Box<dyn Error>> {
    let namespace = new_namespace()?;
    for command in [
        "link set lo up",
        "link add name va type veth peer name vb",
        "link add name vc type veth peer name vd",
        "addr add 10.250.0.2/31 dev va",
        "addr add 45.2.2.2 peer 45.2.2.1/32 dev vc",
        "link set va up",
        "link set vb up",
        "link set vc up",
        "link set vd up",
        "route add 10.250.0.0/16 via 10.250.0.3 dev va",
        "route add 45.9.0.0/24 dev vc scope link",
        "route add 104.16.0.0/24 table 52 nexthop via 10.250.0.3 dev va nexthop dev vc",
        "route add 10.9.0.0/24 via inet6 fe80::1 dev va",
        "route add 10.9.1.0/24 table 52 nexthop via inet6 fe80::1 dev va nexthop dev vc",
        "route add 45.10.0.0/24 tos 0x10 dev vc metric 50 table 70000",
        "route add blackhole 45.11.0.0/24",
        "route add unreachable 45.12.0.0/24",
        "route add prohibit 45.13.0.0/24",
        "route add throw 10.250.10.0/24",
        "route add throw 45.14.0.0/24 table 52",
        "rule add priority 1000 to 10.250.0.0/16 lookup main",
        "rule add priority 2000 to 45.10.0.0/24 lookup 70000",
    ] {
        ip(command)?;
    }
    // The kernel marks a veth running a moment after it is set up, and the
    // recording holds `va` running.
    wait_until_running(namespace.as_fd(), "va")?;
    let mut socket = Socket::open(Family::Route, 0)?;
    let mut live_names = BTreeMap::new();
    for message in socket.dump(&dump_links())? {
        let link = Link::read(&message.message())?.ok_or("not a device")?;
        live_names.insert(link.index, link.name);
    }
    let recorded_names: BTreeMap<u32, String> = [
        (1, "lo"),
        (2, "tunl0"),
        (3, "vb"),
        (4, "va"),
        (5, "vd"),
        (6, "vc"),
    ]
    .into_iter()
    .map(|(index, name)| (index, name.to_owned()))
    .collect();
    let recordings = [
        (
            include_str!("../../../pamir-netlink-messages/tests/it/recorded/addresses.hex"),
            socket.dump(&dump_addresses())?,
        ),
        (
            include_str!("../../../pamir-netlink-messages/tests/it/recorded/routes.hex"),
            socket.dump(&dump_routes())?,
        ),
        (
            include_str!("../../../pamir-netlink-messages/tests/it/recorded/rules.hex"),
            socket.dump(&dump_rules())?,
        ),
        (
            include_str!("../../../pamir-netlink-messages/tests/it/recorded/link.hex"),
            vec![socket.get(&get_link("va"))?],
        ),
    ];
    for (recording, live) in recordings {
        let live: Messages = live
            .into_iter()
            .map(|message| (message.kind, message.body))
            .collect();
        assert_eq!(
            read_all(&live, &live_names)?,
            read_all(&recorded_messages(recording)?, &recorded_names)?
        );
    }

    let answers = recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/answers.hex"
    ))?;
    let recorded_answers: Vec<Option<Answer>> = answers
        .iter()
        .map(|(kind, body)| {
            Message {
                kind: *kind,
                flags: 0,
                sequence: 0,
                body,
            }
            .answer()
        })
        .collect::<Result<_, _>>()?;
    let va = index(&mut socket, "va")?;
    // The requests the recording answers: `10.250.0.2/31` on `va` added
    // with `NLM_F_EXCL`, and then replaced. `va` already holds the address.
    let adding = |flags: u16| -> Request {
        let mut header = [0; 8];
        header[0] = AF_INET;
        header[1] = 31;
        header[4..8].copy_from_slice(&va.to_ne_bytes());
        let mut request = Request::new(RTM_NEWADDR, NLM_F_REQUEST | NLM_F_ACK | flags, &header);
        let octets = Ipv4Addr::new(10, 250, 0, 2).octets();
        request.attribute(IFA_LOCAL, &octets);
        request.attribute(IFA_ADDRESS, &octets);
        request
    };
    let live_answers = [
        socket.ask(&adding(NLM_F_CREATE | NLM_F_EXCL)),
        socket.ask(&adding(NLM_F_REPLACE)),
    ];
    assert_eq!(
        live_answers,
        [Err(NetlinkError::Kernel(Errno::EXIST)), Ok(())]
    );
    assert_eq!(
        recorded_answers,
        [
            Some(Answer::Error {
                errno: u32::try_from(Errno::EXIST.raw_os_error())?
            }),
            Some(Answer::Ack)
        ]
    );
    Ok(())
}

/// The recorded events of nftables and the recorded answer to a request for
/// the generation are the kernel's now, but for the numbers that differ by
/// run: the same three transactions give the same messages, each naming the
/// same family and table, and the generation request built here is answered
/// with a generation and the process that asked.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn the_netfilter_recordings_are_what_the_kernel_says() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let shape = |event: Option<Event>| match event {
        Some(Event::Object { family, table }) => format!("{family} {table}"),
        Some(Event::Generation(generation)) => format!(
            "generation, process {}, name {}",
            generation.process.is_some(),
            generation.name.is_some()
        ),
        None => "none".to_owned(),
    };
    let mut listener = Socket::open(Family::Netfilter, 1 << (NFNLGRP_NFTABLES - 1))?;
    nft(
        &["-f", "-"],
        "table inet pamir-host-a {\n set uplinks { type ifname; }\n}\n",
    )?;
    nft(
        &["-f", "-"],
        "table ip other {\n chain c { type filter hook forward priority 0; }\n}\n",
    )?;
    nft(&["flush", "ruleset"], "")?;
    let live: Vec<(u16, String)> = match listener.receive_queued()? {
        Received::Messages(found) => found
            .iter()
            .map(|message| Ok((message.kind, shape(read_event(&message.message())?))))
            .collect::<Result<_, ReadError>>()?,
        Received::Lost => return Err("events were lost".into()),
    };
    let recording = recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/nftables-events.hex"
    ))?;
    let recorded_events: Vec<(u16, String)> = recording
        .iter()
        .map(|(kind, body)| {
            let message = Message {
                kind: *kind,
                flags: 0,
                sequence: 0,
                body,
            };
            Ok((*kind, shape(read_event(&message)?)))
        })
        .collect::<Result<_, ReadError>>()?;
    assert_eq!(live, recorded_events);

    let mut asking = Socket::open(Family::Netfilter, 0)?;
    let answer = asking.get(&get_generation())?;
    let live_generation = shape(Some(Event::Generation(read_generation(&answer.message())?)));
    let recorded_generation = recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/generation.hex"
    ))?;
    let (kind, body) = recorded_generation
        .first()
        .ok_or("no recorded generation")?;
    let message = Message {
        kind: *kind,
        flags: 0,
        sequence: 0,
        body,
    };
    assert_eq!(
        live_generation,
        shape(Some(Event::Generation(read_generation(&message)?)))
    );

    Ok(())
}

/// The recorded listing of connection records is the kernel's now, for the
/// same UDP datagram, TCP connection, and datagram put in zone 7, but for
/// the records' ids and their order.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn the_conntrack_recording_is_what_the_kernel_says() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&set_up(1))?;
    socket.ask(&new_address(1, "10.250.1.1".parse()?, 32, None))?;
    socket.ask(&new_address(1, "10.250.1.3".parse()?, 32, None))?;
    nft(
        &["-f", "-"],
        "table inet tracked {\n  chain output {\n    type filter hook output priority 0;\n    ct state new accept\n  }\n}\n",
    )?;
    nft(
        &["-f", "-"],
        "table inet zoned {\n  chain output {\n    type filter hook output priority -300;\n    udp dport 5302 ct zone set 7\n  }\n}\n",
    )?;
    let server = UdpSocket::bind("10.250.1.3:5300")?;
    UdpSocket::bind("10.250.1.1:4001")?.send_to(b"hello", server.local_addr()?)?;
    let zoned = UdpSocket::bind("10.250.1.3:5302")?;
    UdpSocket::bind("10.250.1.1:4002")?.send_to(b"hello", zoned.local_addr()?)?;
    let _listener = TcpListener::bind("10.250.1.3:5301")?;
    let client = socket_of(AddressFamily::INET, SocketType::STREAM, None)?;
    bind(&client, &SocketAddrV4::new("10.250.1.1".parse()?, 4100))?;
    connect(&client, &SocketAddrV4::new("10.250.1.3".parse()?, 5301))?;
    let summary = |record: Record| -> Result<String, Box<dyn Error>> {
        Ok(format!("{:?}, zone {:?}", record.summary()?, record.zone))
    };
    let mut live_records = Vec::new();
    let mut listing = Socket::open(Family::Netfilter, 0)?;
    for message in listing.dump(&list_records("10.250.1.1".parse()?))? {
        if let Some(record) = Record::read(&message.message())? {
            live_records.push(summary(record)?);
        }
    }
    let mut recorded_records = Vec::new();
    for (kind, body) in recorded_messages(include_str!(
        "../../../pamir-netlink-messages/tests/it/recorded/conntrack.hex"
    ))? {
        let message = Message {
            kind,
            flags: 0,
            sequence: 0,
            body: &body,
        };
        if let Some(record) = Record::read(&message)? {
            recorded_records.push(summary(record)?);
        }
    }
    live_records.sort();
    recorded_records.sort();
    assert_eq!(live_records, recorded_records);
    Ok(())
}
