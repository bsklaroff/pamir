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
/// message short and closes those that do not fit. A hash cut to two bytes is
/// refused too, and so is a message of a pamird whose relay API has another
/// schema.
#[test]
fn refuses_what_is_not_the_exchange() -> Result<(), Box<dyn Error>> {
    let sockets: Vec<OwnedFd> = (0..5)
        .map(|_| UnixStream::pair().map(|(one, _)| one.into()))
        .collect::<Result<_, _>>()?;
    let borrowed: Vec<BorrowedFd<'_>> = sockets.iter().map(AsFd::as_fd).collect();
    let mut outcomes = String::new();
    for (case, bytes, descriptors) in [
        ("one descriptor", &[7; 32][..], &borrowed[..1]),
        ("three descriptors", &[7; 32][..], &borrowed[..3]),
        ("five descriptors", &[7; 32][..], &borrowed[..5]),
        ("a hash of two bytes", &[7; 2][..], &borrowed[..2]),
        ("another schema", &[8; 32][..], &borrowed[..2]),
        ("the exchange", &[7; 32][..], &borrowed[..2]),
    ] {
        let (pamird, relay) = UnixStream::pair()?;
        send(pamird.as_fd(), bytes, descriptors)?;
        writeln!(
            outcomes,
            "{case}: {:?}",
            receive_sockets(relay.as_fd(), &[7; 32]).map(|_| "both sockets")
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    one descriptor: Err(Descriptors)
    three descriptors: Err(Descriptors)
    five descriptors: Err(Descriptors)
    a hash of two bytes: Err(Short)
    another schema: Err(Schema)
    the exchange: Ok("both sockets")
    "#);
    Ok(())
}
