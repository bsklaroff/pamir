use std::{
    error::Error,
    fmt::Write,
    net::{Ipv4Addr, SocketAddrV4},
};

use insta::assert_snapshot;
use pamir_wire_protocol::stamp::{self, Stamp};

use crate::hex;

/// The exact bytes of the stamp for each kind of connection, and each read
/// back. Egress proxies are written against these bytes.
#[test]
fn each_stamp_as_bytes() -> Result<(), Box<dyn Error>> {
    let outbound = Stamp::Outbound {
        pod: "cli-out".parse()?,
        address: Ipv4Addr::new(93, 184, 216, 34),
        port: 443.try_into()?,
        name: Some("example.com".parse()?),
    };
    let mut bytes = Vec::new();
    outbound.write(&mut bytes);
    assert_snapshot!(hex(&bytes), @"
    0d 0a 0d 0a 00 0d 0a 51 55 49 54 0a 21 11 00 24
    c0 00 00 08 5d b8 d8 22 00 00 01 bb e1 00 07 63
    6c 69 2d 6f 75 74 e2 00 0b 65 78 61 6d 70 6c 65
    2e 63 6f 6d
    ");
    assert_eq!(Stamp::read(&bytes)?, outbound);

    // Without a name, only the destination tells this from an upstream's stamp.
    let unnamed = Stamp::Outbound {
        pod: "cli-out".parse()?,
        address: Ipv4Addr::new(93, 184, 216, 34),
        port: 22.try_into()?,
        name: None,
    };
    let mut bytes = Vec::new();
    unnamed.write(&mut bytes);
    assert_snapshot!(hex(&bytes), @"
    0d 0a 0d 0a 00 0d 0a 51 55 49 54 0a 21 11 00 16
    c0 00 00 08 5d b8 d8 22 00 00 00 16 e1 00 07 63
    6c 69 2d 6f 75 74
    ");
    assert_eq!(Stamp::read(&bytes)?, unnamed);

    let published = Stamp::PublishedPort {
        peer: Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 51234)),
        port: SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 8443),
    };
    let mut bytes = Vec::new();
    published.write(&mut bytes);
    assert_snapshot!(hex(&bytes), @"
    0d 0a 0d 0a 00 0d 0a 51 55 49 54 0a 21 11 00 0f
    cb 00 71 09 c6 33 64 07 c8 22 20 fb e3 00 00
    ");
    assert_eq!(Stamp::read(&bytes)?, published);

    // On loopback the peer's address says nothing, so the writer drops it.
    let on_loopback = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8790);
    let mut bytes = Vec::new();
    Stamp::PublishedPort {
        peer: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 51234)),
        port: on_loopback,
    }
    .write(&mut bytes);
    assert_snapshot!(hex(&bytes), @"
    0d 0a 0d 0a 00 0d 0a 51 55 49 54 0a 21 11 00 0f
    c0 00 00 08 7f 00 00 01 00 00 22 56 e3 00 00
    ");
    assert_eq!(
        Stamp::read(&bytes)?,
        Stamp::PublishedPort {
            peer: None,
            port: on_loopback
        }
    );

    let upstream = Stamp::Upstream {
        pod: "cli-imp".parse()?,
    };
    let mut bytes = Vec::new();
    upstream.write(&mut bytes);
    assert_snapshot!(hex(&bytes), @"
    0d 0a 0d 0a 00 0d 0a 51 55 49 54 0a 21 11 00 16
    c0 00 00 08 c0 00 00 08 00 00 00 00 e1 00 07 63
    6c 69 2d 69 6d 70
    ");
    assert_eq!(Stamp::read(&bytes)?, upstream);
    Ok(())
}

/// The reader skips a field of an unknown type, as every stamp reader should,
/// and refuses a stamp that is none of the three kinds.
#[test]
fn a_stamp_the_relay_did_not_write_is_refused() -> Result<(), Box<dyn Error>> {
    let mut upstream = Vec::new();
    Stamp::Upstream {
        pod: "cli-imp".parse()?,
    }
    .write(&mut upstream);
    let mut outbound = Vec::new();
    Stamp::Outbound {
        pod: "cli-out".parse()?,
        address: Ipv4Addr::new(93, 184, 216, 34),
        port: 22.try_into()?,
        name: None,
    }
    .write(&mut outbound);
    let mut published = Vec::new();
    Stamp::PublishedPort {
        peer: Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 9), 51234)),
        port: SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), 8443),
    }
    .write(&mut published);

    // Appends bytes, and sets the header's length to cover them.
    let with = |stamp: &[u8], more: &[u8]| {
        let mut bytes = stamp.to_vec();
        bytes.extend_from_slice(more);
        let length = u16::try_from(bytes.len() - stamp::PREFIX_LENGTH).unwrap_or(u16::MAX);
        bytes[14..16].copy_from_slice(&length.to_be_bytes());
        bytes
    };
    // The source address is bytes 16 to 20, and the destination's 20 to 24.
    let with_source = |stamp: &[u8]| {
        let mut bytes = stamp.to_vec();
        bytes[16..20].copy_from_slice(&[10, 0, 0, 1]);
        bytes
    };
    let mut local = upstream.clone();
    local[12] = 0x20;
    let mut peer_on_loopback = published.clone();
    peer_on_loopback[20..24].copy_from_slice(&Ipv4Addr::LOCALHOST.octets());
    // The published port's field is the stamp's last three bytes.
    let valued = with(&published[..published.len() - 3], b"\xE3\x00\x01w");
    let mut past_the_end = upstream.clone();
    past_the_end.push(0);
    // An unknown field that brings the stamp to a length of `total`.
    let padded = |total: usize| {
        let value = vec![0; total - upstream.len() - 3];
        let length = u16::try_from(value.len()).unwrap_or(u16::MAX).to_be_bytes();
        with(&upstream, &[&[0xE4][..], &length[..], &value[..]].concat())
    };

    let mut outcomes = String::new();
    for (what, bytes) in [
        (
            "a field of an unknown type",
            with(&upstream, b"\xE4\x00\x01w"),
        ),
        ("the longest stamp", padded(stamp::MAXIMUM_LENGTH)),
        (
            "a stamp one byte too long",
            padded(stamp::MAXIMUM_LENGTH + 1),
        ),
        ("the LOCAL command", local),
        ("a second pod", with(&upstream, b"\xE1\x00\x01p")),
        (
            "a looked-up name with no destination",
            with(&upstream, b"\xE2\x00\x01n"),
        ),
        (
            "a published port that names a pod",
            with(&upstream, b"\xE3\x00\x00"),
        ),
        ("a loopback published port with a peer", peer_on_loopback),
        ("a published port's field with a value", valued),
        ("an upstream's stamp with a source", with_source(&upstream)),
        (
            "a dialed connection's stamp with a source",
            with_source(&outbound),
        ),
        (
            "part of a field after the last",
            with(&upstream, b"\xE4\x00"),
        ),
        ("a byte after the stamp", past_the_end),
        ("a stamp cut short", upstream[..upstream.len() - 1].to_vec()),
    ] {
        writeln!(outcomes, "{what}: {:?}", Stamp::read(&bytes))?;
    }
    assert_snapshot!(outcomes, @r#"
    a field of an unknown type: Ok(Upstream { pod: PodName("cli-imp") })
    the longest stamp: Ok(Upstream { pod: PodName("cli-imp") })
    a stamp one byte too long: Err(StampError)
    the LOCAL command: Err(StampError)
    a second pod: Err(StampError)
    a looked-up name with no destination: Err(StampError)
    a published port that names a pod: Err(StampError)
    a loopback published port with a peer: Err(StampError)
    a published port's field with a value: Err(StampError)
    an upstream's stamp with a source: Err(StampError)
    a dialed connection's stamp with a source: Err(StampError)
    part of a field after the last: Err(StampError)
    a byte after the stamp: Err(StampError)
    a stamp cut short: Err(StampError)
    "#);
    Ok(())
}
