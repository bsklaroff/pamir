use std::{
    error::Error,
    fmt::Write,
    io::IoSlice,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
};

use insta::assert_snapshot;
use pamir_netwall::receive_sockets;
use rustix::{
    cmsg_space,
    net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg},
};

/// Sends `bytes` with `descriptors` on `connection`, as one message.
fn send(
    connection: BorrowedFd<'_>,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
) -> Result<(), Box<dyn Error>> {
    let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(5))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(descriptors)) {
        return Err("no room for the descriptors".into());
    }
    sendmsg(
        connection,
        &[IoSlice::new(bytes)],
        &mut control,
        SendFlags::empty(),
    )?;
    Ok(())
}

/// The relay refuses a message that is not the exchange's message: one
/// descriptor where two belong, three, and five, which overflow the room
/// the relay gives them, aligned to four, so that the kernel cuts the
/// message short and closes those that do not fit. A version cut to two
/// bytes is refused too.
#[test]
fn refuses_what_is_not_the_exchange() -> Result<(), Box<dyn Error>> {
    let sockets: Vec<OwnedFd> = (0..5)
        .map(|_| UnixStream::pair().map(|(one, _)| one.into()))
        .collect::<Result<_, _>>()?;
    let borrowed: Vec<BorrowedFd<'_>> = sockets.iter().map(AsFd::as_fd).collect();
    let mut outcomes = String::new();
    for (case, bytes, descriptors) in [
        ("one descriptor", &[1, 0, 0, 0][..], &borrowed[..1]),
        ("three descriptors", &[1, 0, 0, 0][..], &borrowed[..3]),
        ("five descriptors", &[1, 0, 0, 0][..], &borrowed[..5]),
        ("a version of two bytes", &[1, 0][..], &borrowed[..2]),
    ] {
        let (pamird, relay) = UnixStream::pair()?;
        send(pamird.as_fd(), bytes, descriptors)?;
        writeln!(
            outcomes,
            "{case}: {:?}",
            receive_sockets(relay.as_fd()).map(|(version, _)| version)
        )?;
    }
    assert_snapshot!(outcomes, @"
    one descriptor: Err(Descriptors)
    three descriptors: Err(Descriptors)
    five descriptors: Err(Descriptors)
    a version of two bytes: Err(Short)
    ");
    Ok(())
}
