use std::{
    error::Error,
    fmt::Write,
    fs::{self, File},
    io::Read,
    net::{TcpListener, TcpStream, UdpSocket},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
};

use insta::assert_snapshot;
use pamir_netlink_messages::route::{Address, Link, dump_addresses, dump_links, new_address};
use pamir_netwall::{Family, Range, Socket, bind_resolver, in_namespace, make_or_find};
use rustix::{
    fs::{CWD, FileType, Mode, mknodat},
    mount::{UnmountFlags, unmount},
    net::sockopt::{socket_acceptconn, socket_type},
};
use tempfile::tempdir_in;

use crate::new_namespace;

/// Loopback's state, written out: up or down, and its addresses.
fn loopback() -> Result<String, Box<dyn Error>> {
    let mut socket = Socket::open(Family::Route, 0)?;
    let mut text = String::new();
    for message in socket.dump(&dump_links())? {
        let link = Link::read(&message.message())?.ok_or("not a device")?;
        if link.name == "lo" {
            write!(text, "lo {}", if link.up { "up" } else { "down" })?;
        }
    }
    for message in socket.dump(&dump_addresses())? {
        if let Some(address) = Address::read(&message.message())? {
            write!(text, ", {}/{}", address.local, address.length)?;
        }
    }
    Ok(text)
}

/// The inode of the network namespace of the descriptor `namespace`. The
/// inode tells one namespace from another.
fn inode(namespace: &OwnedFd) -> Result<u64, Box<dyn Error>> {
    Ok(File::from(namespace.try_clone()?).metadata()?.ino())
}

/// Unmounts a pin, so that the temporary directory that holds it can go.
fn unpin(pin: &Path) -> Result<(), Box<dyn Error>> {
    unmount(pin, UnmountFlags::DETACH)?;
    Ok(())
}

/// A first start makes the namespace, writes its kernel's settings, sets its
/// loopback, and pins it, and the thread is back in its own namespace
/// afterwards. The settings turn forwarding, redirects, source routes, and IPv6
/// off, whatever the machine's first namespace holds, both for every device
/// and for a device made later, such as a pod's veth. A second start finds the
/// same namespace, by its inode, and changes nothing. A start under another
/// range removes the old resolver's address, an address with a peer, and two
/// addresses in one subnet, and adds the new resolver's address. The kernel
/// removes the second of the two with the first, unless it promotes
/// secondaries, where either `all`'s setting or the device's asks for it, so
/// promotion is turned off in both for the step. A plain file or a FIFO where
/// the pin goes is taken as no namespace, and a namespace is made over it. A
/// directory where the pin goes is refused, and the thread is back in its own
/// namespace after the failed making, and after a panic inside the namespace
/// unwinds.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn makes_and_finds_the_namespace() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let pin = directory.path().join("netwall");
    let mut outcomes = String::new();

    let namespace = make_or_find(&pin, Range::DEFAULT)?;
    writeln!(
        outcomes,
        "made: {}",
        in_namespace(namespace.as_fd(), loopback)??
    )?;
    writeln!(outcomes, "the thread's own: {}", loopback()?)?;
    let settings = in_namespace(namespace.as_fd(), || -> Result<String, Box<dyn Error>> {
        let mut text = String::new();
        for setting in [
            "ipv4/ip_forward",
            "ipv4/conf/all/accept_source_route",
            "ipv4/conf/default/accept_source_route",
            "ipv4/conf/all/accept_redirects",
            "ipv4/conf/default/accept_redirects",
            "ipv4/conf/all/send_redirects",
            "ipv4/conf/default/send_redirects",
            "ipv6/conf/all/disable_ipv6",
            "ipv6/conf/default/disable_ipv6",
        ] {
            let value = fs::read_to_string(Path::new("/proc/sys/net").join(setting))?;
            write!(text, " {setting}={}", value.trim())?;
        }
        Ok(text)
    })??;
    writeln!(outcomes, "made, its settings:{settings}")?;

    let found = make_or_find(&pin, Range::DEFAULT)?;
    writeln!(
        outcomes,
        "found: {}, the same namespace: {}",
        in_namespace(found.as_fd(), loopback)??,
        inode(&found)? == inode(&namespace)?
    )?;

    in_namespace(found.as_fd(), || -> Result<(), Box<dyn Error>> {
        let mut socket = Socket::open(Family::Route, 0)?;
        socket.ask(&new_address(1, "10.250.9.9".parse()?, 32, None))?;
        socket.ask(&new_address(
            1,
            "10.9.9.9".parse()?,
            32,
            Some("10.9.9.10".parse()?),
        ))?;
        fs::write("/proc/sys/net/ipv4/conf/all/promote_secondaries", "0")?;
        fs::write("/proc/sys/net/ipv4/conf/lo/promote_secondaries", "0")?;
        socket.ask(&new_address(1, "10.9.0.1".parse()?, 24, None))?;
        socket.ask(&new_address(1, "10.9.0.2".parse()?, 24, None))?;
        Ok(())
    })??;
    let other: Range = "10.251.0.0/16".parse()?;
    let corrected = make_or_find(&pin, other)?;
    writeln!(
        outcomes,
        "another range: {}, the same namespace: {}",
        in_namespace(corrected.as_fd(), loopback)??,
        inode(&corrected)? == inode(&namespace)?
    )?;

    let plain = directory.path().join("plain");
    fs::write(&plain, "")?;
    let over = make_or_find(&plain, Range::DEFAULT)?;
    writeln!(
        outcomes,
        "over a plain file: {}, another namespace: {}",
        in_namespace(over.as_fd(), loopback)??,
        inode(&over)? != inode(&namespace)?
    )?;
    let fifo = directory.path().join("fifo");
    mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o644), 0)?;
    let over_fifo = make_or_find(&fifo, Range::DEFAULT)?;
    writeln!(
        outcomes,
        "over a FIFO: {}, another namespace: {}",
        in_namespace(over_fifo.as_fd(), loopback)??,
        inode(&over_fifo)? != inode(&namespace)?
    )?;
    let refused = match make_or_find(directory.path(), Range::DEFAULT) {
        Ok(_) => "made".to_owned(),
        Err(error) => error
            .to_string()
            .replace(&directory.path().display().to_string(), "<directory>"),
    };
    writeln!(outcomes, "a directory: {refused}")?;
    writeln!(outcomes, "the thread's own after: {}", loopback()?)?;
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        in_namespace(namespace.as_fd(), || panic!("a panic inside the namespace"))
    }));
    writeln!(
        outcomes,
        "after a panic inside the namespace, unwound {}: the thread's own: {}",
        unwound.is_err(),
        loopback()?
    )?;
    unpin(&pin)?;
    unpin(&plain)?;
    unpin(&fifo)?;
    assert_snapshot!(outcomes, @"
    made: lo up, 127.0.0.1/8, 10.250.0.1/32
    the thread's own: lo down
    made, its settings: ipv4/ip_forward=0 ipv4/conf/all/accept_source_route=0 ipv4/conf/default/accept_source_route=0 ipv4/conf/all/accept_redirects=0 ipv4/conf/default/accept_redirects=0 ipv4/conf/all/send_redirects=0 ipv4/conf/default/send_redirects=0 ipv6/conf/all/disable_ipv6=1 ipv6/conf/default/disable_ipv6=1
    found: lo up, 127.0.0.1/8, 10.250.0.1/32, the same namespace: true
    another range: lo up, 127.0.0.1/8, 10.251.0.1/32, the same namespace: true
    over a plain file: lo up, 127.0.0.1/8, 10.250.0.1/32, another namespace: true
    over a FIFO: lo up, 127.0.0.1/8, 10.250.0.1/32, another namespace: true
    a directory: making the pin <directory>: Is a directory (os error 21)
    the thread's own after: lo down
    after a panic inside the namespace, unwound true: the thread's own: lo down
    ");
    Ok(())
}

/// The resolver's two sockets are bound on port 53 of the resolver's
/// address inside the netwall, from a thread that stays in its own
/// namespace: a datagram socket and a listening stream socket, by the
/// kernel's own word for each. A second binding is refused while the first
/// pair is held. Once the pair is dropped after a TCP connection that the
/// resolver's side closed, as when the relay restarts, the sockets are bound
/// again.
#[test]
#[ignore = "needs a network namespace of its own: `just test-system`"]
fn binds_the_resolvers_sockets_in_the_netwall() -> Result<(), Box<dyn Error>> {
    new_namespace()?;
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let pin = directory.path().join("netwall");
    let namespace = make_or_find(&pin, Range::DEFAULT)?;
    let sockets = bind_resolver(namespace.as_fd(), Range::DEFAULT.resolver())?;
    let described = format!(
        "{:?} listening {}; {:?} listening {}",
        socket_type(&sockets.datagram)?,
        socket_acceptconn(&sockets.datagram)?,
        socket_type(&sockets.listening)?,
        socket_acceptconn(&sockets.listening)?
    );
    let again = bind_resolver(namespace.as_fd(), Range::DEFAULT.resolver()).map(|_| ());
    let datagram = UdpSocket::from(sockets.datagram);
    let listening = TcpListener::from(sockets.listening);
    let shown = format!(
        "datagram {}, listening {}; {described}; again while held: {:?}",
        datagram.local_addr()?,
        listening.local_addr()?,
        again.map_err(|error| error.kind())
    );
    let mut client = in_namespace(namespace.as_fd(), || {
        TcpStream::connect((Range::DEFAULT.resolver(), 53))
    })??;
    let (accepted, _) = listening.accept()?;
    drop(accepted);
    // The end of the stream shows that the resolver's side closed first, so
    // that side waits out `TIME_WAIT`.
    let ended = client.read(&mut [0; 1])?;
    drop(client);
    drop(datagram);
    drop(listening);
    let after = bind_resolver(namespace.as_fd(), Range::DEFAULT.resolver()).map(|_| ());
    unpin(&pin)?;
    assert_snapshot!(
        format!(
            "{shown}; read after the resolver closed: {ended}; again after: {:?}",
            after.map_err(|error| error.kind())
        ),
        @"datagram 10.250.0.1:53, listening 10.250.0.1:53; SocketType(2) listening false; SocketType(1) listening true; again while held: Err(AddrInUse); read after the resolver closed: 0; again after: Ok(())"
    );
    Ok(())
}
