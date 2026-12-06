use std::{
    error::Error,
    fmt::Write,
    fs, io,
    io::ErrorKind,
    iter::repeat_n,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    time::Duration,
};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    conntrack::list_records,
    route::{Link, NewRoute, delete_link, get_link, new_address, new_route, new_veth, set_up},
};
use pamir_netwall::{
    BlockNumber, Family, HostTable, NetwallTable, Opened, Pair, PairNumber, Prefix, Range, Side,
    Socket, end_pod, in_namespace, records_of, start_pod, veth_name,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{
        AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, bind, connect, ipproto, recv,
        sendto, socket_with,
        sockopt::{Timeout, set_socket_timeout, socket_error},
    },
};

use crate::{ip, new_namespace, nft, other_namespace, wait_until_running};

/// How long a test waits for a packet the netwall should drop. A dropped
/// connection is only ever seen by its waiting this long and getting
/// nothing.
const DROPPED: Duration = Duration::from_millis(300);

/// How long a connection over IPv6 that should open is given. A new link
/// finds its first IPv6 neighbour only after some hundreds of milliseconds,
/// longer than [`DROPPED`].
const FIRST_NEIGHBOUR: Duration = Duration::from_secs(5);

/// A netwall joined to the host, as `pamir.md` draws it: the test's own
/// namespace stands for the host, and holds the destinations a pod dials.
struct Rig {
    netwall: OwnedFd,
    range: Range,
}

/// The rig's netwall table, for `range`.
fn netwall_table(range: Range) -> Result<NetwallTable, Box<dyn Error>> {
    let pair = range.pair(BlockNumber::FIRST, PairNumber::new(0).ok_or("no pair")?);
    Ok(NetwallTable {
        resolver: range.resolver(),
        nodeaddrs: vec!["45.1.1.30".parse()?],
        denied: vec!["93.184.216.34".parse()?],
        routed: vec!["45.1.1.40".parse()?],
        opened: vec![
            Opened {
                source: Prefix::address(pair.pod),
                destination: "10.1.2.3".parse()?,
                port: 443,
            },
            Opened {
                source: Prefix::address(pair.pod),
                destination: "45.1.1.30".parse()?,
                port: 81,
            },
        ],
    })
}

/// A netwall joined to the calling thread's namespace, the host, by `up`
/// and `pamir0`, forwarding, with the netwall's table loaded: `nodeaddrs`
/// holds `45.1.1.30`, `denied` holds `93.184.216.34`, `routed` holds
/// `45.1.1.40`, and `opened` opens `10.1.2.3:443` to the first pod's pair.
/// The host holds the destinations on its loopback, and routes the range
/// back by `pamir0`. The netwall's loopback holds the resolver's address.
fn rig() -> Result<Rig, Box<dyn Error>> {
    new_namespace()?;
    // A new namespace takes the machine's reverse-path filter, which may
    // drop a spoofed packet in the host before the netwall's rule is put
    // to the test. Turned off here and in the netwall, it leaves the
    // table's own rule as the only thing that drops one.
    for scope in ["all", "default"] {
        fs::write(format!("/proc/sys/net/ipv4/conf/{scope}/rp_filter"), "0")?;
    }
    let host: OwnedFd = fs::File::open("/proc/thread-self/ns/net")?.into();
    let netwall = other_namespace()?;
    let range = Range::DEFAULT;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&set_up(1))?;
    for address in [
        "10.1.2.3",
        "93.184.216.34",
        "45.1.1.20",
        "45.1.1.30",
        "45.1.1.40",
    ] {
        socket.ask(&new_address(1, address.parse()?, 32, None))?;
    }
    // A table that tracks connections, as a host with a firewall has, so
    // the host holds records of the pods' connections too.
    nft(
        &["-f", "-"],
        "table inet tracked {\n  chain input {\n    type filter hook input priority 0;\n    ct state new accept\n  }\n}\n",
    )?;
    let host_descriptor = u32::try_from(host.as_raw_fd())?;
    in_namespace(netwall.as_fd(), || -> Result<(), Box<dyn Error>> {
        // A new namespace takes the machine's reverse-path filter, and the
        // filter may drop a spoofed packet itself. Turned off, it leaves the
        // table's own rule as the only thing that drops one.
        for scope in ["all", "default"] {
            fs::write(format!("/proc/sys/net/ipv4/conf/{scope}/rp_filter"), "0")?;
        }
        let mut socket = Socket::open(Family::Route, 0)?;
        socket.ask(&set_up(1))?;
        socket.ask(&new_address(1, range.resolver(), 32, None))?;
        socket.ask(&new_veth("up", "pamir0", host_descriptor))?;
        let up = Link::read(&socket.get(&get_link("up"))?.message())?
            .ok_or("not a device")?
            .index;
        socket.ask(&new_address(up, range.netwall_link(), 31, None))?;
        socket.ask(&set_up(up))?;
        socket.ask(&new_route(&NewRoute {
            destination: Ipv4Addr::UNSPECIFIED,
            length: 0,
            gateway: range.host_link(),
            device: up,
            source: None,
        }))?;
        nft(&["-f", "-"], &netwall_table(range)?.render(Side::A))?;
        fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
        Ok(())
    })??;
    let pamir0 = Link::read(&socket.get(&get_link("pamir0"))?.message())?
        .ok_or("not a device")?
        .index;
    socket.ask(&new_address(pamir0, range.host_link(), 31, None))?;
    socket.ask(&set_up(pamir0))?;
    socket.ask(&new_route(&NewRoute {
        destination: range.prefix().network(),
        length: 16,
        gateway: range.netwall_link(),
        device: pamir0,
        source: None,
    }))?;
    wait_until_running(host.as_fd(), "pamir0")?;
    wait_until_running(netwall.as_fd(), "up")?;
    Ok(Rig { netwall, range })
}

/// The pair numbered `number` in the range's first block.
fn pair(rig: &Rig, number: u8) -> Result<Pair, Box<dyn Error>> {
    Ok(rig.range.pair(
        BlockNumber::FIRST,
        PairNumber::new(number).ok_or("no pair")?,
    ))
}

/// Starts a pod's network in `pod` on pair 0, and waits until both ends of
/// its veth are running.
fn start_running_pod(rig: &Rig, pod: BorrowedFd<'_>, name: &str) -> Result<(), Box<dyn Error>> {
    start_running_pod_on(rig, pod, name, pair(rig, 0)?)
}

/// Starts a pod's network in `pod` on `pair`, and waits until both ends of
/// its veth are running.
fn start_running_pod_on(
    rig: &Rig,
    pod: BorrowedFd<'_>,
    name: &str,
    pair: Pair,
) -> Result<(), Box<dyn Error>> {
    start_pod(rig.netwall.as_fd(), pod, name, pair)?;
    wait_until_running(rig.netwall.as_fd(), name)?;
    wait_until_running(pod, "eth0")
}

/// Whether a TCP connection from the pod to `destination` is opened.
fn connects(pod: BorrowedFd<'_>, destination: &str) -> Result<String, Box<dyn Error>> {
    let destination: SocketAddr = destination.parse()?;
    Ok(in_namespace(pod, || {
        match TcpStream::connect_timeout(&destination, DROPPED) {
            Ok(_) => "connected".to_owned(),
            Err(error) if error.kind() == ErrorKind::TimedOut => "dropped".to_owned(),
            Err(error) => format!("{error}"),
        }
    })?)
}

/// Sends a connection's first packet from `source` to `destination`, in the
/// pod's namespace, and waits as long as a dropped packet takes. The answer
/// to a packet from another pod's address goes to that pod, so the caller
/// tells by the host's records whether the packet arrived.
fn send_from(
    pod: BorrowedFd<'_>,
    source: Ipv4Addr,
    destination: SocketAddrV4,
) -> Result<(), Box<dyn Error>> {
    in_namespace(pod, || -> Result<(), Box<dyn Error>> {
        let socket = socket_with(
            AddressFamily::INET,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        bind(&socket, &SocketAddrV4::new(source, 0))?;
        match connect(&socket, &destination) {
            Ok(()) | Err(Errno::INPROGRESS) => {}
            Err(error) => return Err(error.into()),
        }
        let timeout = Timespec::try_from(DROPPED)?;
        poll(&mut [PollFd::new(&socket, PollFlags::IN)], Some(&timeout))?;
        Ok(())
    })?
}

/// Whether a TCP connection from `source` to `destination`, in `namespace`,
/// is opened within [`DROPPED`].
fn connects_from(
    namespace: BorrowedFd<'_>,
    source: Ipv4Addr,
    destination: SocketAddrV4,
) -> Result<String, Box<dyn Error>> {
    in_namespace(namespace, || -> Result<String, Box<dyn Error>> {
        let socket = socket_with(
            AddressFamily::INET,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        bind(&socket, &SocketAddrV4::new(source, 0))?;
        match connect(&socket, &destination) {
            Ok(()) | Err(Errno::INPROGRESS) => {}
            Err(error) => return Err(error.into()),
        }
        let timeout = Timespec::try_from(DROPPED)?;
        let ready = poll(&mut [PollFd::new(&socket, PollFlags::OUT)], Some(&timeout))?;
        Ok(match (ready, socket_error(&socket)?) {
            (0, _) => "dropped".to_owned(),
            (_, Ok(())) => "connected".to_owned(),
            (_, Err(error)) => error.to_string(),
        })
    })?
}

/// How many connection records of `address` the calling thread's namespace
/// holds.
fn records(address: Ipv4Addr) -> Result<usize, Box<dyn Error>> {
    let mut socket = Socket::open(Family::Netfilter, 0)?;
    let listing = socket.dump(&list_records(address))?;
    Ok(records_of(address, listing.iter().map(|message| message.message()))?.len())
}

/// An IPv4 packet that carries an empty UDP datagram from `source` to
/// `destination`, with `options` words of IP options, each four no-ops. The
/// kernel fills in the header's length and checksum.
fn udp_packet(source: SocketAddrV4, destination: SocketAddrV4, options: u8) -> Vec<u8> {
    let mut packet = vec![0x40 | (5 + options), 0, 0, 0, 0, 0, 0, 0, 64, 17, 0, 0];
    packet.extend_from_slice(&source.ip().octets());
    packet.extend_from_slice(&destination.ip().octets());
    packet.extend(repeat_n(1, usize::from(options) * 4));
    packet.extend_from_slice(&source.port().to_be_bytes());
    packet.extend_from_slice(&destination.port().to_be_bytes());
    packet.extend_from_slice(&8_u16.to_be_bytes());
    packet.extend_from_slice(&[0, 0]);
    packet
}

/// An IPv4 packet that carries a TCP segment from `source` to `destination`
/// with the TCP flags `flags`, and with no data. The kernel fills in the IP
/// header's length and checksum. The segment's own checksum is worked out
/// here, since connection tracking marks a segment with a wrong one invalid.
fn tcp_packet(source: SocketAddrV4, destination: SocketAddrV4, flags: u8) -> Vec<u8> {
    let mut segment = Vec::new();
    segment.extend_from_slice(&source.port().to_be_bytes());
    segment.extend_from_slice(&destination.port().to_be_bytes());
    segment.extend_from_slice(&1_u32.to_be_bytes());
    segment.extend_from_slice(&0_u32.to_be_bytes());
    segment.extend_from_slice(&[5 << 4, flags, 0xff, 0xff, 0, 0, 0, 0]);
    let mut pseudo = Vec::new();
    pseudo.extend_from_slice(&source.ip().octets());
    pseudo.extend_from_slice(&destination.ip().octets());
    pseudo.extend_from_slice(&[0, 6, 0, 20]);
    pseudo.extend_from_slice(&segment);
    let mut sum: u32 = pseudo
        .chunks(2)
        .map(|word| u32::from(u16::from_be_bytes([word[0], word[1]])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let checksum = !u16::try_from(sum).unwrap_or(u16::MAX);
    segment[16..18].copy_from_slice(&checksum.to_be_bytes());
    let mut packet = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 6, 0, 0];
    packet.extend_from_slice(&source.ip().octets());
    packet.extend_from_slice(&destination.ip().octets());
    packet.extend(segment);
    packet
}

/// Whether a TCP segment to `port` with the flags `flags` reaches the raw
/// socket `socket`, which takes every TCP segment the calling thread's
/// namespace receives, within [`DROPPED`].
fn segment_arrives(socket: &OwnedFd, port: u16, flags: u8) -> Result<&'static str, Box<dyn Error>> {
    set_socket_timeout(socket, Timeout::Recv, Some(DROPPED))?;
    let mut buffer = [0; 128];
    loop {
        let read = match recv(socket, &mut buffer[..], RecvFlags::empty()) {
            Ok((read, _)) => read,
            Err(Errno::AGAIN) => return Ok("dropped"),
            Err(error) => return Err(error.into()),
        };
        let header = usize::from(buffer[0] & 0x0f) * 4;
        if let Some(segment) = buffer.get(header..read)
            && segment.len() >= 14
            && u16::from_be_bytes([segment[2], segment[3]]) == port
            && segment[13] == flags
        {
            return Ok("arrived");
        }
    }
}

/// Sends `packet` whole, header and all, from the pod's namespace.
fn send_raw(pod: BorrowedFd<'_>, packet: &[u8], to: Ipv4Addr) -> Result<(), Box<dyn Error>> {
    in_namespace(pod, || -> Result<(), Box<dyn Error>> {
        let socket = socket_with(
            AddressFamily::INET,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(ipproto::RAW),
        )?;
        sendto(
            &socket,
            packet,
            SendFlags::empty(),
            &SocketAddrV4::new(to, 0),
        )?;
        Ok(())
    })?
}

/// Whether a datagram reaches `socket` within [`DROPPED`].
fn arrives(socket: &OwnedFd) -> Result<&'static str, Box<dyn Error>> {
    set_socket_timeout(socket, Timeout::Recv, Some(DROPPED))?;
    let mut buffer = [0; 64];
    match recv(socket, &mut buffer[..], RecvFlags::empty()) {
        Ok(_) => Ok("arrived"),
        Err(Errno::AGAIN) => Ok("dropped"),
        Err(error) => Err(error.into()),
    }
}

/// Runs `ip` with `arguments` in `namespace`.
fn ip_in(namespace: BorrowedFd<'_>, arguments: &str) -> Result<(), Box<dyn Error>> {
    in_namespace(namespace, || ip(arguments))?
}

/// A pod's packets meet the netwall's table: a connection to the address and
/// port an opening names for it is let through, one to another port of the
/// same non-public address is dropped, one to a denied public address is
/// dropped, and one to another public address is let through. An opening
/// for one pod's address is that pod's alone: a second pod that dials it
/// from its own address is dropped, and so is a second pod that sends from
/// the first pod's address, as the host's records show, while the first
/// pod's own connection leaves a record. One pod cannot reach another. The
/// host's own addresses and what the host routes out of no uplink are
/// dropped. A packet with IP options, a TCP segment that connection
/// tracking marks invalid, a protocol other than TCP, UDP, and ICMP, IPv6,
/// and a public source the pod does not hold are dropped. A pod's echo
/// request reaches a public address, and the host's ICMP error for a pod's
/// datagram reaches the pod. The host would not translate an invalid
/// segment, so it would leave with the pod's address. In the netwall
/// itself, only DNS on the resolver's address is served, over TCP and UDP,
/// and only to pods: the host reaches neither the resolver nor a pod, so
/// nothing the host or the internet opens reaches a pod.
///
/// Each drop has a control that the same rig lets through: the opened port
/// beside the port not opened, the public address beside the denied one, the
/// host's own addresses, and the routed one, the first pod's connection and
/// record beside the second pod's and beside the spoofed source's, the other
/// pod reaching a public address, the same UDP packet without options, a SYN
/// beside a segment with SYN and FIN together, UDP and ICMP beside GRE, the
/// pod's IPv6 connection to the host while the netwall's table is removed,
/// DNS beside another port and beside another of the netwall's addresses,
/// and the pod's own connections beside the host's. So a check of a drop
/// fails where the rule that drops is missing, and not only where nothing
/// gets through.
///
/// The test takes over five seconds. A drop is seen only by a wait of
/// [`DROPPED`] that gets nothing, and the test checks seventeen drops.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn holds_a_pod_to_its_openings() -> Result<(), Box<dyn Error>> {
    let rig = rig()?;
    let _listeners = [
        TcpListener::bind("10.1.2.3:443")?,
        TcpListener::bind("10.1.2.3:444")?,
        TcpListener::bind("93.184.216.34:80")?,
        TcpListener::bind("45.1.1.20:80")?,
        TcpListener::bind("45.1.1.30:80")?,
        TcpListener::bind("45.1.1.30:81")?,
        TcpListener::bind("45.1.1.40:80")?,
    ];
    let pod = other_namespace()?;
    let name = veth_name(&"web".parse()?, &"proxy".parse()?);
    start_running_pod(&rig, pod.as_fd(), &name)?;
    let other = other_namespace()?;
    let other_pair = pair(&rig, 1)?;
    start_running_pod_on(
        &rig,
        other.as_fd(),
        &veth_name(&"web".parse()?, &"worker".parse()?),
        other_pair,
    )?;
    let first = pair(&rig, 0)?.pod;
    let _other_listener = in_namespace(other.as_fd(), || {
        TcpListener::bind(SocketAddrV4::new(other_pair.pod, 80))
    })??;
    let mut outcomes = String::new();
    // The other pod is reached before it is given the first pod's address.
    // With that address, it would drop the first pod's packets itself.
    writeln!(
        outcomes,
        "the other pod: {}",
        connects(
            pod.as_fd(),
            &SocketAddrV4::new(other_pair.pod, 80).to_string()
        )?
    )?;
    writeln!(
        outcomes,
        "  the other pod to a public address: {}",
        connects(other.as_fd(), "45.1.1.20:80")?
    )?;
    writeln!(
        outcomes,
        "the other pod to the first pod's opening: {}",
        connects(other.as_fd(), "10.1.2.3:443")?
    )?;
    in_namespace(other.as_fd(), || -> Result<(), Box<dyn Error>> {
        let mut socket = Socket::open(Family::Route, 0)?;
        let eth0 = Link::read(&socket.get(&get_link("eth0"))?.message())?
            .ok_or("not a device")?
            .index;
        socket.ask(&new_address(eth0, first, 32, None))?;
        Ok(())
    })??;
    send_from(other.as_fd(), first, "10.1.2.3:443".parse()?)?;
    writeln!(
        outcomes,
        "the opening from another pod with the first pod's address: records {}",
        records(first)?
    )?;
    writeln!(
        outcomes,
        "opened: {}",
        connects(pod.as_fd(), "10.1.2.3:443")?
    )?;
    writeln!(
        outcomes,
        "  records of the first pod's address: {}",
        records(first)?
    )?;
    writeln!(
        outcomes,
        "non-public, not opened: {}",
        connects(pod.as_fd(), "10.1.2.3:444")?
    )?;
    writeln!(
        outcomes,
        "denied: {}",
        connects(pod.as_fd(), "93.184.216.34:80")?
    )?;
    writeln!(
        outcomes,
        "public: {}",
        connects(pod.as_fd(), "45.1.1.20:80")?
    )?;
    writeln!(
        outcomes,
        "the host's own address: {}",
        connects(pod.as_fd(), "45.1.1.30:80")?
    )?;
    writeln!(
        outcomes,
        "  the port opened there: {}",
        connects(pod.as_fd(), "45.1.1.30:81")?
    )?;
    writeln!(
        outcomes,
        "routed out of no uplink: {}",
        connects(pod.as_fd(), "45.1.1.40:80")?
    )?;

    let receiving: OwnedFd = UdpSocket::bind("45.1.1.20:5400")?.into();
    let source = SocketAddrV4::new(first, 4500);
    let destination: SocketAddrV4 = "45.1.1.20:5400".parse()?;
    send_raw(
        pod.as_fd(),
        &udp_packet(source, destination, 0),
        *destination.ip(),
    )?;
    writeln!(outcomes, "UDP: {}", arrives(&receiving)?)?;
    send_raw(
        pod.as_fd(),
        &udp_packet(source, destination, 1),
        *destination.ip(),
    )?;
    writeln!(outcomes, "UDP with IP options: {}", arrives(&receiving)?)?;
    let tcp = socket_with(
        AddressFamily::INET,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        Some(ipproto::TCP),
    )?;
    let segment_destination: SocketAddrV4 = "45.1.1.20:5401".parse()?;
    send_raw(
        pod.as_fd(),
        &tcp_packet(SocketAddrV4::new(first, 4501), segment_destination, 0x02),
        *segment_destination.ip(),
    )?;
    writeln!(outcomes, "a SYN: {}", segment_arrives(&tcp, 5401, 0x02)?)?;
    send_raw(
        pod.as_fd(),
        &tcp_packet(SocketAddrV4::new(first, 4502), segment_destination, 0x03),
        *segment_destination.ip(),
    )?;
    writeln!(
        outcomes,
        "SYN and FIN together, invalid: {}",
        segment_arrives(&tcp, 5401, 0x03)?
    )?;
    let gre = socket_with(
        AddressFamily::INET,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        Some(ipproto::GRE),
    )?;
    in_namespace(pod.as_fd(), || -> Result<(), Box<dyn Error>> {
        let sending = socket_with(
            AddressFamily::INET,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(ipproto::GRE),
        )?;
        sendto(
            &sending,
            &[0; 4],
            SendFlags::empty(),
            &SocketAddrV4::new(*destination.ip(), 0),
        )?;
        Ok(())
    })??;
    writeln!(outcomes, "GRE: {}", arrives(&gre)?)?;
    let icmp = socket_with(
        AddressFamily::INET,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        Some(ipproto::ICMP),
    )?;
    in_namespace(pod.as_fd(), || -> Result<(), Box<dyn Error>> {
        let sending = socket_with(
            AddressFamily::INET,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(ipproto::ICMP),
        )?;
        // An echo request, with its checksum, of identifier 0 and sequence 0.
        sendto(
            &sending,
            &[8, 0, 0xf7, 0xff, 0, 0, 0, 0],
            SendFlags::empty(),
            &SocketAddrV4::new(*destination.ip(), 0),
        )?;
        Ok(())
    })??;
    writeln!(outcomes, "  an echo request: {}", arrives(&icmp)?)?;
    let refused = in_namespace(pod.as_fd(), || -> io::Result<String> {
        let socket = UdpSocket::bind(SocketAddrV4::new(first, 0))?;
        socket.connect("45.1.1.20:5409")?;
        socket.send(b"hello")?;
        socket.set_read_timeout(Some(DROPPED))?;
        Ok(match socket.recv(&mut [0; 16]) {
            Ok(_) => "a reply".to_owned(),
            Err(error) if error.kind() == ErrorKind::WouldBlock => "nothing".to_owned(),
            Err(error) => error.to_string(),
        })
    })??;
    writeln!(
        outcomes,
        "the host's ICMP error to a datagram for a closed port: {refused}"
    )?;

    let spoofed: Ipv4Addr = "45.9.9.9".parse()?;
    in_namespace(pod.as_fd(), || -> Result<(), Box<dyn Error>> {
        let mut socket = Socket::open(Family::Route, 0)?;
        let eth0 = Link::read(&socket.get(&get_link("eth0"))?.message())?
            .ok_or("not a device")?
            .index;
        socket.ask(&new_address(eth0, spoofed, 32, None))?;
        Ok(())
    })??;
    send_from(pod.as_fd(), spoofed, "45.1.1.20:80".parse()?)?;
    writeln!(
        outcomes,
        "a public source the pod does not hold: records {}",
        records(spoofed)?
    )?;

    let resolver = rig.range.resolver();
    let netwall_end = pair(&rig, 0)?.netwall;
    let (_served, served_udp) = in_namespace(rig.netwall.as_fd(), || -> io::Result<_> {
        Ok((
            [
                TcpListener::bind((resolver, 53))?,
                TcpListener::bind((resolver, 54))?,
                TcpListener::bind((netwall_end, 53))?,
            ],
            [
                OwnedFd::from(UdpSocket::bind((resolver, 53))?),
                OwnedFd::from(UdpSocket::bind((resolver, 54))?),
            ],
        ))
    })??;
    writeln!(
        outcomes,
        "the netwall's DNS: {}",
        connects(pod.as_fd(), &SocketAddrV4::new(resolver, 53).to_string())?
    )?;
    writeln!(
        outcomes,
        "the netwall's other ports: {}",
        connects(pod.as_fd(), &SocketAddrV4::new(resolver, 54).to_string())?
    )?;
    writeln!(
        outcomes,
        "DNS on the netwall's end of the pod's veth: {}",
        connects(pod.as_fd(), &SocketAddrV4::new(netwall_end, 53).to_string())?
    )?;
    for (port, served) in [53, 54].into_iter().zip(&served_udp) {
        in_namespace(pod.as_fd(), || -> io::Result<_> {
            UdpSocket::bind(SocketAddrV4::new(first, 0))?.send_to(b"query", (resolver, port))
        })??;
        writeln!(
            outcomes,
            "the netwall's UDP port {port}: {}",
            arrives(served)?
        )?;
    }
    let host: OwnedFd = fs::File::open("/proc/thread-self/ns/net")?.into();
    writeln!(
        outcomes,
        "the host to the netwall's DNS: {}",
        connects(host.as_fd(), &SocketAddrV4::new(resolver, 53).to_string())?
    )?;
    let _served_in_the_pod = in_namespace(pod.as_fd(), || {
        TcpListener::bind(SocketAddrV4::new(first, 8080))
    })??;
    writeln!(
        outcomes,
        "the host into the pod, from a public address: {}",
        connects_from(
            host.as_fd(),
            "45.1.1.20".parse()?,
            SocketAddrV4::new(first, 8080)
        )?
    )?;

    // IPv6 across the netwall, as a host that forwards it would carry it.
    ip_in(pod.as_fd(), "-6 addr add fd00::2/64 dev eth0 nodad")?;
    ip_in(pod.as_fd(), "-6 route add default via fd00::1 dev eth0")?;
    in_namespace(rig.netwall.as_fd(), || -> Result<(), Box<dyn Error>> {
        fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1")?;
        ip(&format!("-6 addr add fd00::1/64 dev {name} nodad"))?;
        ip("-6 addr add fd01::1/64 dev up nodad")?;
        ip("-6 route add default via fd01::2 dev up")?;
        Ok(())
    })??;
    ip("-6 addr add fd01::2/64 dev pamir0 nodad")?;
    ip("-6 addr add fd02::5/128 dev lo nodad")?;
    ip("-6 route add fd00::/64 via fd01::1 dev pamir0")?;
    let _six = TcpListener::bind("[fd02::5]:80")?;
    in_namespace(rig.netwall.as_fd(), || {
        nft(&["delete", "table", "inet", Side::A.netwall_name()], "")
    })??;
    writeln!(
        outcomes,
        "IPv6 from the pod, with the netwall's table removed: {}",
        connects(pod.as_fd(), "[fd02::5]:80")?
    )?;
    in_namespace(pod.as_fd(), || -> Result<(), Box<dyn Error>> {
        let sending = socket_with(
            AddressFamily::INET,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(ipproto::GRE),
        )?;
        sendto(
            &sending,
            &[0; 4],
            SendFlags::empty(),
            &SocketAddrV4::new(*destination.ip(), 0),
        )?;
        Ok(())
    })??;
    writeln!(
        outcomes,
        "GRE, with the netwall's table removed: {}",
        arrives(&gre)?
    )?;
    in_namespace(rig.netwall.as_fd(), || {
        nft(&["-f", "-"], &netwall_table(rig.range)?.render(Side::A))
    })??;
    writeln!(
        outcomes,
        "IPv6 from the pod: {}",
        connects(pod.as_fd(), "[fd02::5]:80")?
    )?;
    assert_snapshot!(outcomes, @"
    the other pod: dropped
      the other pod to a public address: connected
    the other pod to the first pod's opening: dropped
    the opening from another pod with the first pod's address: records 0
    opened: connected
      records of the first pod's address: 1
    non-public, not opened: dropped
    denied: dropped
    public: connected
    the host's own address: dropped
      the port opened there: connected
    routed out of no uplink: dropped
    UDP: arrived
    UDP with IP options: dropped
    a SYN: arrived
    SYN and FIN together, invalid: dropped
    GRE: dropped
      an echo request: arrived
    the host's ICMP error to a datagram for a closed port: Connection refused (os error 111)
    a public source the pod does not hold: records 0
    the netwall's DNS: connected
    the netwall's other ports: dropped
    DNS on the netwall's end of the pod's veth: dropped
    the netwall's UDP port 53: arrived
    the netwall's UDP port 54: dropped
    the host to the netwall's DNS: dropped
    the host into the pod, from a public address: dropped
    IPv6 from the pod, with the netwall's table removed: connected
    GRE, with the netwall's table removed: arrived
    IPv6 from the pod: dropped
    ");
    Ok(())
}

/// A pod's packets meet the host's table. A pod leaves by an uplink, and the
/// host masquerades it, so the far side sees the host's address, while what the
/// host forwards for another network keeps its source. A pod does not leave by
/// a device that is no uplink, though the netwall lets the packet through, but
/// for a port opened there to that pod alone. A pod reaches no service of the
/// host's own but an opened one. Where pamird turned forwarding on, the host
/// forwards nothing between its other networks, and without that rule it does.
/// The rule holds IPv4 alone, since pamird turns on IPv4's forwarding alone, so
/// the host still forwards IPv6 between its other networks. The uplink is
/// `wan0`, to an internet namespace at `45.2.0.2`. The other device is `lan0`,
/// to a network namespace at `100.200.5.2`. Both addresses are public, so the
/// netwall lets a pod's packets to them through.
///
/// The test takes about two seconds. Each of its four drops is seen only by
/// a wait of [`DROPPED`] that gets nothing, and its IPv6 connection waits for
/// the link's first neighbour.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn holds_a_pod_to_the_hosts_table() -> Result<(), Box<dyn Error>> {
    let rig = rig()?;
    let host: OwnedFd = fs::File::open("/proc/thread-self/ns/net")?.into();
    let internet = other_namespace()?;
    let network = other_namespace()?;
    let mut socket = Socket::open(Family::Route, 0)?;
    socket.ask(&new_veth(
        "wan0",
        "eth0",
        u32::try_from(internet.as_raw_fd())?,
    ))?;
    socket.ask(&new_veth(
        "lan0",
        "eth0",
        u32::try_from(network.as_raw_fd())?,
    ))?;
    ip("addr add 45.2.0.1/24 dev wan0")?;
    ip("link set wan0 up")?;
    ip("addr add 100.200.5.1/24 dev lan0")?;
    ip("link set lan0 up")?;
    fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
    ip_in(internet.as_fd(), "addr add 45.2.0.2/24 dev eth0")?;
    ip_in(internet.as_fd(), "link set eth0 up")?;
    ip_in(internet.as_fd(), "route add 100.200.5.0/24 via 45.2.0.1")?;
    ip_in(network.as_fd(), "addr add 100.200.5.2/24 dev eth0")?;
    ip_in(network.as_fd(), "link set eth0 up")?;
    ip_in(network.as_fd(), "route add default via 100.200.5.1")?;
    wait_until_running(host.as_fd(), "wan0")?;
    wait_until_running(host.as_fd(), "lan0")?;
    wait_until_running(internet.as_fd(), "eth0")?;
    wait_until_running(network.as_fd(), "eth0")?;
    let pod_address = pair(&rig, 0)?.pod;
    let mut table = HostTable {
        range: rig.range,
        opened: vec![
            Opened {
                source: Prefix::address(pod_address),
                destination: "10.1.2.3".parse()?,
                port: 443,
            },
            Opened {
                source: Prefix::address(pod_address),
                destination: "100.200.5.2".parse()?,
                port: 80,
            },
        ],
        uplinks: vec!["wan0".parse()?],
        forwarding_rule: false,
    };
    nft(&["-f", "-"], &table.render(Side::A))?;
    let _served = [
        TcpListener::bind("10.1.2.3:443")?,
        TcpListener::bind("45.1.1.20:80")?,
    ];
    let far = in_namespace(internet.as_fd(), || TcpListener::bind("45.2.0.2:80"))??;
    let _near = in_namespace(network.as_fd(), || {
        Ok::<_, io::Error>([
            TcpListener::bind("100.200.5.2:80")?,
            TcpListener::bind("100.200.5.2:81")?,
        ])
    })??;
    let pod = other_namespace()?;
    start_running_pod(
        &rig,
        pod.as_fd(),
        &veth_name(&"web".parse()?, &"proxy".parse()?),
    )?;
    let other = other_namespace()?;
    start_running_pod_on(
        &rig,
        other.as_fd(),
        &veth_name(&"web".parse()?, &"worker".parse()?),
        pair(&rig, 1)?,
    )?;
    let mut outcomes = String::new();
    // The far side accepts only a connection that was opened, so a wrong
    // table fails by its outcomes and not by the test's timeout.
    let reaches_far = |outcomes: &mut String, from: BorrowedFd<'_>| -> Result<(), Box<dyn Error>> {
        let connected = connects(from, "45.2.0.2:80")?;
        writeln!(outcomes, "{connected}")?;
        if connected == "connected" {
            let (_, seen) = far.accept()?;
            writeln!(outcomes, "  the far side sees: {}", seen.ip())?;
        }
        Ok(())
    };
    write!(
        outcomes,
        "the other network to the internet, with no forwarding rule: "
    )?;
    reaches_far(&mut outcomes, network.as_fd())?;
    table.forwarding_rule = true;
    nft(&["-f", "-"], &table.render(Side::A))?;
    write!(outcomes, "by the uplink: ")?;
    reaches_far(&mut outcomes, pod.as_fd())?;
    writeln!(
        outcomes,
        "by a device that is no uplink: {}",
        connects(pod.as_fd(), "100.200.5.2:81")?
    )?;
    writeln!(
        outcomes,
        "  the port opened there: {}",
        connects(pod.as_fd(), "100.200.5.2:80")?
    )?;
    writeln!(
        outcomes,
        "  the port opened there, from another pod: {}",
        connects(other.as_fd(), "100.200.5.2:80")?
    )?;
    writeln!(
        outcomes,
        "the host's opened service: {}",
        connects(pod.as_fd(), "10.1.2.3:443")?
    )?;
    writeln!(
        outcomes,
        "another service of the host's own: {}",
        connects(pod.as_fd(), "45.1.1.20:80")?
    )?;
    writeln!(
        outcomes,
        "the other network to the internet, through the host: {}",
        connects(network.as_fd(), "45.2.0.2:80")?
    )?;
    fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1")?;
    ip("-6 addr add fd05::1/64 dev lan0 nodad")?;
    ip("-6 addr add fd06::1/64 dev wan0 nodad")?;
    ip_in(network.as_fd(), "-6 addr add fd05::2/64 dev eth0 nodad")?;
    ip_in(network.as_fd(), "-6 route add default via fd05::1")?;
    ip_in(internet.as_fd(), "-6 addr add fd06::2/64 dev eth0 nodad")?;
    ip_in(internet.as_fd(), "-6 route add fd05::/64 via fd06::1")?;
    let _six = in_namespace(internet.as_fd(), || TcpListener::bind("[fd06::2]:80"))??;
    let six: SocketAddr = "[fd06::2]:80".parse()?;
    let reached = in_namespace(network.as_fd(), || {
        TcpStream::connect_timeout(&six, FIRST_NEIGHBOUR).is_ok()
    })?;
    writeln!(
        outcomes,
        "the other network to the internet over IPv6, through the host: connected {reached}"
    )?;
    assert_snapshot!(outcomes, @"
    the other network to the internet, with no forwarding rule: connected
      the far side sees: 100.200.5.2
    by the uplink: connected
      the far side sees: 45.2.0.1
    by a device that is no uplink: dropped
      the port opened there: connected
      the port opened there, from another pod: dropped
    the host's opened service: connected
    another service of the host's own: dropped
    the other network to the internet, through the host: dropped
    the other network to the internet over IPv6, through the host: connected true
    ");
    Ok(())
}

/// The fate of a dead pod's late reply. Pod A sends a datagram, and
/// the server's first reply reaches it. A is ended with `end_pod`, or by
/// removing only its veth where `deleted` is false. Pod B is given A's
/// address, and binds the same port. The server then sends a late reply,
/// and B sends a datagram of its own, whose reply shows that B's veth
/// carries packets. Each outcome names the datagram that arrived, so a late
/// reply that is only slow shows in place of B's own reply.
fn late_reply(deleted: bool) -> Result<String, Box<dyn Error>> {
    let rig = rig()?;
    let server = UdpSocket::bind("45.1.1.20:5000")?;
    let pair = rig
        .range
        .pair(BlockNumber::FIRST, PairNumber::new(0).ok_or("no pair")?);
    let name = veth_name(&"web".parse()?, &"proxy".parse()?);
    let pod_port = SocketAddr::from((pair.pod, 4000));
    let mut buffer = [0; 16];
    let mut outcomes = String::new();
    let first = other_namespace()?;
    start_running_pod(&rig, first.as_fd(), &name)?;
    let talking = in_namespace(first.as_fd(), || UdpSocket::bind(pod_port))??;
    talking.send_to(b"hello", "45.1.1.20:5000")?;
    server.recv_from(&mut buffer)?;
    server.send_to(b"first", pod_port)?;
    writeln!(outcomes, "the first reply: {}", received(&talking, None)?)?;
    if deleted {
        let records = end_pod(rig.netwall.as_fd(), &name, pair.pod)?;
        writeln!(
            outcomes,
            "records deleted in the netwall and the host: {records}"
        )?;
    } else {
        in_namespace(rig.netwall.as_fd(), || -> Result<(), Box<dyn Error>> {
            let mut socket = Socket::open(Family::Route, 0)?;
            let veth = Link::read(&socket.get(&get_link(&name))?.message())?
                .ok_or("not a device")?
                .index;
            socket.ask(&delete_link(veth))?;
            Ok(())
        })??;
    }
    drop(talking);
    let second = other_namespace()?;
    start_running_pod(&rig, second.as_fd(), &name)?;
    let listening = in_namespace(second.as_fd(), || UdpSocket::bind(pod_port))??;
    server.send_to(b"late", pod_port)?;
    let wait = deleted.then_some(DROPPED);
    writeln!(outcomes, "the late reply: {}", received(&listening, wait)?)?;
    listening.send_to(b"hello", "45.1.1.20:5000")?;
    server.recv_from(&mut buffer)?;
    server.send_to(b"own", pod_port)?;
    writeln!(
        outcomes,
        "the new pod's own reply: {}",
        received(&listening, None)?
    )?;
    Ok(outcomes)
}

/// The text of the datagram that reaches `socket`, or `nothing` where none
/// arrives within `wait`. A read that expects a datagram has no `wait`, and
/// the test's timeout bounds it.
fn received(socket: &UdpSocket, wait: Option<Duration>) -> Result<String, Box<dyn Error>> {
    socket.set_read_timeout(wait)?;
    let mut buffer = [0; 16];
    match socket.recv_from(&mut buffer) {
        Ok((length, _)) => Ok(String::from_utf8_lossy(&buffer[..length]).into_owned()),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok("nothing".to_owned()),
        Err(error) => Err(error.into()),
    }
}

/// A pod's end deletes its connection records, so a late reply to it
/// reaches no pod, not even the next pod given its address.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_dead_pods_late_reply_reaches_no_pod() -> Result<(), Box<dyn Error>> {
    assert_snapshot!(late_reply(true)?, @"
    the first reply: first
    records deleted in the netwall and the host: 2
    the late reply: nothing
    the new pod's own reply: own
    ");
    Ok(())
}

/// Without the deletion, the record of the dead pod's connection lets a
/// late reply in, and it reaches the next pod given the address: the fault
/// that the deletion prevents.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn a_late_reply_reaches_the_next_pod_without_the_deletion() -> Result<(), Box<dyn Error>> {
    assert_snapshot!(late_reply(false)?, @"
    the first reply: first
    the late reply: late
    the new pod's own reply: own
    ");
    Ok(())
}
