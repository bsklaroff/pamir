use std::{error::Error, fmt::Write, os::fd::OwnedFd, thread};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    ReadError,
    kernel::{NLM_F_DUMP_INTR, NLM_F_MULTI, NLMSG_DONE, NLMSG_ERROR, RTM_NEWLINK},
    messages,
    route::{Link, dump_links, get_link, set_up},
};
use pamir_netwall::{Family, NetlinkError, Owned, Received, Socket};
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, bind, getsockname,
    netlink::{self, SocketAddrNetlink},
    recv, send, sendto, socket_with, socketpair,
};

/// A pair of datagram sockets: one for the socket under test, and one for
/// the test. The test answers on its socket as the kernel would.
fn pair() -> Result<(OwnedFd, OwnedFd), Box<dyn Error>> {
    Ok(socketpair(
        AddressFamily::UNIX,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?)
}

/// A message as the kernel writes one: its header and its body.
fn message(kind: u16, flags: u16, sequence: u32, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(16 + body.len()).unwrap_or(u32::MAX);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length.to_ne_bytes());
    bytes.extend_from_slice(&kind.to_ne_bytes());
    bytes.extend_from_slice(&flags.to_ne_bytes());
    bytes.extend_from_slice(&sequence.to_ne_bytes());
    bytes.extend_from_slice(&0_u32.to_ne_bytes());
    bytes.extend_from_slice(body);
    bytes.resize((bytes.len() + 3) & !3, 0);
    bytes
}

/// A device's message, named `name`, numbered `index`.
fn link(sequence: u32, flags: u16, index: u32, name: &str) -> Vec<u8> {
    let mut body = vec![0; 16];
    body[4..8].copy_from_slice(&index.to_ne_bytes());
    let mut value = name.as_bytes().to_vec();
    value.push(0);
    let length = u16::try_from(4 + value.len()).unwrap_or(u16::MAX);
    body.extend_from_slice(&length.to_ne_bytes());
    body.extend_from_slice(&3_u16.to_ne_bytes());
    body.extend_from_slice(&value);
    message(RTM_NEWLINK, flags, sequence, &body)
}

/// The test's side: reads one request, and returns its sequence number.
fn request_sequence(kernel: &OwnedFd) -> Result<u32, Box<dyn Error>> {
    let mut buffer = vec![0; 4096];
    let (read, _) = recv(kernel, &mut buffer[..], RecvFlags::empty())?;
    let request = messages(&buffer[..read]).next().ok_or("no request")??;
    Ok(request.sequence)
}

/// On a socket pair with the test as the kernel: an acknowledgment, an error,
/// a request for one device answered after a stale answer, one answered with an
/// error, and one answered with an acknowledgment in place of the device, a
/// dump over several datagrams with a stale answer ahead of it, a dump
/// interrupted by a change and asked for again, a dump the kernel cut short, a
/// dump interrupted at every attempt, and a datagram longer than the buffer,
/// after which the socket asks nothing more. Everything queued is taken at
/// once.
#[test]
fn asks_dumps_and_listens() -> Result<(), Box<dyn Error>> {
    let (ours, kernel) = pair()?;
    let mut socket = Socket::from_descriptor(ours);
    let answers = thread::Builder::new().spawn(move || -> Result<OwnedFd, String> {
        let run = || -> Result<(), Box<dyn Error>> {
            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &message(NLMSG_ERROR, 0, sequence, &[0; 20]),
                SendFlags::empty(),
            )?;

            let sequence = request_sequence(&kernel)?;
            let mut body = (-17_i32).to_ne_bytes().to_vec();
            body.extend_from_slice(&[0; 16]);
            send(
                &kernel,
                &message(NLMSG_ERROR, 0, sequence, &body),
                SendFlags::empty(),
            )?;

            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &link(sequence - 1, 0, 9, "stale"),
                SendFlags::empty(),
            )?;
            send(&kernel, &link(sequence, 0, 2, "eth0"), SendFlags::empty())?;
            let sequence = request_sequence(&kernel)?;
            let mut body = (-19_i32).to_ne_bytes().to_vec();
            body.extend_from_slice(&[0; 16]);
            send(
                &kernel,
                &message(NLMSG_ERROR, 0, sequence, &body),
                SendFlags::empty(),
            )?;
            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &message(NLMSG_ERROR, 0, sequence, &[0; 20]),
                SendFlags::empty(),
            )?;

            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &link(sequence - 1, NLM_F_MULTI, 9, "stale"),
                SendFlags::empty(),
            )?;
            let mut first = link(sequence, NLM_F_MULTI, 1, "lo");
            first.extend(link(sequence, NLM_F_MULTI, 2, "eth0"));
            send(&kernel, &first, SendFlags::empty())?;
            let mut second = link(sequence, NLM_F_MULTI, 3, "pamir0");
            second.extend(message(NLMSG_DONE, NLM_F_MULTI, sequence, &[0; 4]));
            send(&kernel, &second, SendFlags::empty())?;

            let sequence = request_sequence(&kernel)?;
            let mut interrupted = link(sequence, NLM_F_MULTI | NLM_F_DUMP_INTR, 1, "lo");
            interrupted.extend(message(
                NLMSG_DONE,
                NLM_F_MULTI | NLM_F_DUMP_INTR,
                sequence,
                &[0; 4],
            ));
            send(&kernel, &interrupted, SendFlags::empty())?;
            let sequence = request_sequence(&kernel)?;
            let mut whole = link(sequence, NLM_F_MULTI, 1, "lo");
            whole.extend(link(sequence, NLM_F_MULTI, 4, "up"));
            whole.extend(message(NLMSG_DONE, NLM_F_MULTI, sequence, &[0; 4]));
            send(&kernel, &whole, SendFlags::empty())?;

            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &message(NLMSG_DONE, NLM_F_MULTI, sequence, &(-4_i32).to_ne_bytes()),
                SendFlags::empty(),
            )?;
            for _ in 0..8 {
                let sequence = request_sequence(&kernel)?;
                send(
                    &kernel,
                    &message(NLMSG_DONE, NLM_F_MULTI | NLM_F_DUMP_INTR, sequence, &[0; 4]),
                    SendFlags::empty(),
                )?;
            }
            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &message(RTM_NEWLINK, NLM_F_MULTI, sequence, &vec![0; 70_000]),
                SendFlags::empty(),
            )?;

            send(
                &kernel,
                &link(0, 0, 5, "pmr0a1b2c3d4e5f"),
                SendFlags::empty(),
            )?;
            send(&kernel, &link(0, 0, 6, "tun1"), SendFlags::empty())?;
            Ok(())
        };
        run().map_err(|error| error.to_string())?;
        Ok(kernel)
    })?;

    let mut outcomes = String::new();
    writeln!(outcomes, "ask: {:?}", socket.ask(&set_up(2)))?;
    match socket.ask(&set_up(2)) {
        Ok(()) => writeln!(outcomes, "ask: Ok")?,
        Err(error) => writeln!(outcomes, "ask: {error}")?,
    }
    let names = |found: Vec<Owned>| -> Result<Vec<String>, ReadError> {
        found
            .iter()
            .filter_map(|message| {
                Link::read(&message.message())
                    .map(|link| link.map(|link| link.name))
                    .transpose()
            })
            .collect()
    };
    let got = |gotten: Result<Owned, NetlinkError>| -> Result<String, ReadError> {
        match gotten {
            Ok(message) => Ok(format!("{:?}", names(vec![message])?)),
            Err(error) => Ok(error.to_string()),
        }
    };
    writeln!(
        outcomes,
        "get, after a stale answer: {}",
        got(socket.get(&get_link("eth0")))?
    )?;
    writeln!(
        outcomes,
        "get, an error: {}",
        got(socket.get(&get_link("eth9")))?
    )?;
    writeln!(
        outcomes,
        "get, an acknowledgment: {}",
        got(socket.get(&get_link("eth0")))?
    )?;
    writeln!(
        outcomes,
        "dump in two datagrams: {:?}",
        names(socket.dump(&dump_links())?)?
    )?;
    writeln!(
        outcomes,
        "dump interrupted, then asked again: {:?}",
        names(socket.dump(&dump_links())?)?
    )?;
    let outcome = |dumped: Result<Vec<Owned>, NetlinkError>| match dumped {
        Ok(found) => format!("{} messages", found.len()),
        Err(error) => error.to_string(),
    };
    writeln!(
        outcomes,
        "dump cut short: {}",
        outcome(socket.dump(&dump_links()))
    )?;
    writeln!(
        outcomes,
        "dump interrupted at every attempt: {}",
        outcome(socket.dump(&dump_links()))
    )?;
    writeln!(
        outcomes,
        "dump too long: {}",
        outcome(socket.dump(&dump_links()))
    )?;
    match socket.ask(&set_up(2)) {
        Ok(()) => writeln!(outcomes, "ask after: Ok")?,
        Err(error) => writeln!(outcomes, "ask after: {error}")?,
    }
    let kernel = answers.join().map_err(|_| "the kernel's side panicked")??;
    match socket.receive_queued()? {
        Received::Messages(found) => {
            let names: Vec<String> = found
                .iter()
                .filter_map(|message| {
                    Link::read(&message.message())
                        .map(|link| link.map(|link| link.name))
                        .transpose()
                })
                .collect::<Result<_, _>>()?;
            writeln!(outcomes, "queued: {names:?}")?;
        }
        Received::Lost => writeln!(outcomes, "queued: lost")?,
    }
    writeln!(outcomes, "queued again: {:?}", socket.receive_queued()?)?;
    drop(kernel);
    assert_snapshot!(outcomes, @r#"
    ask: Ok(())
    ask: the kernel refused: File exists (os error 17)
    get, after a stale answer: ["eth0"]
    get, an error: the kernel refused: No such device (os error 19)
    get, an acknowledgment: the kernel answered with no object where one was asked for
    dump in two datagrams: ["lo", "eth0", "pamir0"]
    dump interrupted, then asked again: ["lo", "up"]
    dump cut short: the kernel refused: Interrupted system call (os error 4)
    dump interrupted at every attempt: every attempt at a dump was interrupted by a change to what it lists
    dump too long: the kernel's answer was longer than the buffer
    ask after: a dump failed part way on the netlink socket, so the socket asks nothing more
    queued: ["pmr0a1b2c3d4e5f", "tun1"]
    queued again: Messages([])
    "#);
    Ok(())
}

/// A listener takes a datagram longer than its buffer for a loss, and one
/// whose message gives a length the datagram does not hold: the messages of
/// each are gone. What was queued after it is discarded, and the next take
/// finds nothing.
#[test]
fn takes_a_datagram_it_cannot_read_for_a_loss() -> Result<(), Box<dyn Error>> {
    let (ours, kernel) = pair()?;
    let mut socket = Socket::from_descriptor(ours);
    let mut outcomes = String::new();
    send(&kernel, &vec![0; 70_000], SendFlags::empty())?;
    send(&kernel, &link(0, 0, 4, "tun1"), SendFlags::empty())?;
    writeln!(outcomes, "too long: {:?}", socket.receive_queued()?)?;
    writeln!(outcomes, "then: {:?}", socket.receive_queued()?)?;
    let mut lying = link(0, 0, 5, "tun2");
    lying[0] += 8;
    send(&kernel, &lying, SendFlags::empty())?;
    send(&kernel, &link(0, 0, 4, "tun1"), SendFlags::empty())?;
    writeln!(
        outcomes,
        "a length it does not hold: {:?}",
        socket.receive_queued()?
    )?;
    writeln!(outcomes, "then: {:?}", socket.receive_queued()?)?;
    assert_snapshot!(outcomes, @"
    too long: Lost
    then: Messages([])
    a length it does not hold: Lost
    then: Messages([])
    ");
    Ok(())
}

/// A dump whose end cannot be read leaves the socket asking nothing more.
#[test]
fn refuses_requests_after_an_unreadable_dump() -> Result<(), Box<dyn Error>> {
    let (ours, kernel) = pair()?;
    let mut socket = Socket::from_descriptor(ours);
    let answers = thread::Builder::new().spawn(move || -> Result<OwnedFd, String> {
        let run = || -> Result<(), Box<dyn Error>> {
            let sequence = request_sequence(&kernel)?;
            send(
                &kernel,
                &message(NLMSG_ERROR, 0, sequence, &[0; 2]),
                SendFlags::empty(),
            )?;
            Ok(())
        };
        run().map_err(|error| error.to_string())?;
        Ok(kernel)
    })?;
    let dumped = socket.dump(&dump_links()).map(|found| found.len());
    let asked = socket.ask(&set_up(2));
    let kernel = answers.join().map_err(|_| "the kernel's side panicked")??;
    drop(kernel);
    assert_snapshot!(format!("{dumped:?}\n{asked:?}"), @r#"
    Err(Read(Short("an error")))
    Err(Unfinished)
    "#);
    Ok(())
}

/// A datagram that another process sent to the socket is dropped unread,
/// so no process that shares the namespace can forge an answer. The test
/// sends it from a second socket, of a family on which any user may send.
#[test]
fn drops_a_datagram_another_process_sent() -> Result<(), Box<dyn Error>> {
    let open = || -> Result<OwnedFd, Box<dyn Error>> {
        let socket = socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            Some(netlink::USERSOCK),
        )?;
        bind(&socket, &SocketAddrNetlink::new(0, 0))?;
        Ok(socket)
    };
    let ours = open()?;
    let other = open()?;
    let port = SocketAddrNetlink::try_from(getsockname(&ours)?)?.pid();
    sendto(
        &other,
        &link(0, 0, 9, "forged"),
        SendFlags::empty(),
        &SocketAddrNetlink::new(port, 0),
    )?;
    let mut peeked = [0; 64];
    let (queued, _) = recv(
        &ours,
        &mut peeked[..],
        RecvFlags::PEEK | RecvFlags::DONTWAIT,
    )?;
    let mut socket = Socket::from_descriptor(ours);
    assert_snapshot!(
        format!("queued: {queued} bytes; taken: {:?}", socket.receive_queued()?),
        @"queued: 44 bytes; taken: Messages([])"
    );
    Ok(())
}

/// A dump of devices from the real kernel, in the namespace the test runs
/// in, which holds `lo` whatever else it holds. Any user may ask for such a
/// dump.
#[test]
fn dumps_the_real_kernels_devices() -> Result<(), Box<dyn Error>> {
    let mut socket = Socket::open(Family::Route, 0)?;
    let names: Vec<String> = socket
        .dump(&dump_links())?
        .iter()
        .filter_map(|message| {
            Link::read(&message.message())
                .map(|link| link.map(|link| link.name))
                .transpose()
        })
        .collect::<Result<_, _>>()?;
    assert!(names.iter().any(|name| name == "lo"), "{names:?}");
    Ok(())
}
