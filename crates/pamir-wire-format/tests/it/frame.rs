use std::{error::Error, fmt::Write, net::Ipv4Addr};

use insta::assert_snapshot;
use pamir_wire_format::frame::{
    self, FramingError, NetshimControl, NetshimOpen, RelayControl, RelayOpen, Version,
};

use crate::hex;

/// The exact bytes of the frames that open a connection from netshim. A netshim
/// speaks these for as long as its pod runs, so the bytes of version 1 must
/// never change.
#[test]
fn what_netshim_opens_a_connection_with() -> Result<(), Box<dyn Error>> {
    let named = NetshimOpen::EgressProxy {
        address: Ipv4Addr::new(240, 0, 0, 7),
        port: 443.try_into()?,
        name: Some("example.com".parse()?),
    };
    let mut bytes = Vec::new();
    named.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"
    01 01 00 12 f0 00 00 07 01 bb 0b 65 78 61 6d 70
    6c 65 2e 63 6f 6d
    ");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(NetshimOpen::header(*framing)?.fields(fields)?, named);

    let unnamed = NetshimOpen::EgressProxy {
        address: Ipv4Addr::new(93, 184, 216, 34),
        port: 22.try_into()?,
        name: None,
    };
    let mut bytes = Vec::new();
    unnamed.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"01 01 00 07 5d b8 d8 22 00 16 00");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(NetshimOpen::header(*framing)?.fields(fields)?, unnamed);

    let file = NetshimOpen::Upstream {
        upstream: "public".parse()?,
        pod: None,
    };
    let mut bytes = Vec::new();
    file.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"01 02 00 08 06 70 75 62 6c 69 63 00");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(NetshimOpen::header(*framing)?.fields(fields)?, file);

    let directory = NetshimOpen::Upstream {
        upstream: "stream".parse()?,
        pod: Some("ws-3".parse()?),
    };
    let mut bytes = Vec::new();
    directory.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"01 02 00 0c 06 73 74 72 65 61 6d 04 77 73 2d 33");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(NetshimOpen::header(*framing)?.fields(fields)?, directory);
    Ok(())
}

/// The exact bytes of the frames that open a connection from the relay.
#[test]
fn what_the_relay_opens_a_connection_with() -> Result<(), Box<dyn Error>> {
    let listener = RelayOpen::Listener {
        listener: "stream".parse()?,
    };
    let mut bytes = Vec::new();
    listener.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"01 10 00 07 06 73 74 72 65 61 6d");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(RelayOpen::header(*framing)?.fields(fields)?, listener);

    let mut bytes = Vec::new();
    RelayOpen::Control.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"01 11 00 00");
    let (framing, fields) = bytes
        .split_first_chunk()
        .ok_or("a frame begins with its framing")?;
    assert_eq!(
        RelayOpen::header(*framing)?.fields(fields)?,
        RelayOpen::Control
    );
    Ok(())
}

/// The exact bytes of a control connection's messages, in each direction.
#[test]
fn the_messages_of_a_control_connection() -> Result<(), Box<dyn Error>> {
    let from_the_relay = [
        RelayControl::UpstreamPodsBegin {
            upstream: "stream".parse()?,
        },
        RelayControl::UpstreamPodAdd {
            upstream: "stream".parse()?,
            pod: "ws-3".parse()?,
        },
        RelayControl::UpstreamPodsEnd {
            upstream: "stream".parse()?,
        },
        RelayControl::UpstreamPodRemove {
            upstream: "stream".parse()?,
            pod: "ws-3".parse()?,
        },
    ];
    let mut bytes = Vec::new();
    for message in &from_the_relay {
        message.write(Version::One, &mut bytes);
    }
    assert_snapshot!(hex(&bytes), @"
    01 20 00 07 06 73 74 72 65 61 6d 01 21 00 0c 06
    73 74 72 65 61 6d 04 77 73 2d 33 01 23 00 07 06
    73 74 72 65 61 6d 01 22 00 0c 06 73 74 72 65 61
    6d 04 77 73 2d 33
    ");
    let mut rest = bytes.as_slice();
    for message in &from_the_relay {
        let (framing, after) = rest
            .split_first_chunk()
            .ok_or("a frame begins with its framing")?;
        let header = RelayControl::header(*framing)?;
        let (fields, after) = after.split_at(header.length());
        assert_eq!(&header.fields(fields)?, message);
        rest = after;
    }
    assert!(rest.is_empty());

    let from_netshim = [
        NetshimControl::ListenerBound {
            listener: "stream".parse()?,
        },
        NetshimControl::ListenersReported,
        NetshimControl::ListenerUnbound {
            listener: "stream".parse()?,
        },
        NetshimControl::DnsLookupsRefused {
            count: 3.try_into()?,
        },
    ];
    let mut bytes = Vec::new();
    for message in &from_netshim {
        message.write(Version::One, &mut bytes);
    }
    assert_snapshot!(hex(&bytes), @"
    01 30 00 07 06 73 74 72 65 61 6d 01 32 00 00 01
    31 00 07 06 73 74 72 65 61 6d 01 33 00 04 00 00
    00 03
    ");
    let mut rest = bytes.as_slice();
    for message in &from_netshim {
        let (framing, after) = rest
            .split_first_chunk()
            .ok_or("a frame begins with its framing")?;
        let header = NetshimControl::header(*framing)?;
        let (fields, after) = after.split_at(header.length());
        assert_eq!(&header.fields(fields)?, message);
        rest = after;
    }
    assert!(rest.is_empty());
    Ok(())
}

/// The kinds of version 1, written out separately from the crate's own table:
/// the byte for each, who sends it, and its smallest and largest length of
/// fields.
const KINDS: [(u8, Sender, usize, usize); 12] = [
    (0x01, Sender::NetshimOpening, 7, 260),
    (0x02, Sender::NetshimOpening, 3, 94),
    (0x10, Sender::RelayOpening, 2, 30),
    (0x11, Sender::RelayOpening, 0, 0),
    (0x20, Sender::RelayOnControl, 2, 30),
    (0x21, Sender::RelayOnControl, 4, 94),
    (0x22, Sender::RelayOnControl, 4, 94),
    (0x23, Sender::RelayOnControl, 2, 30),
    (0x30, Sender::NetshimOnControl, 2, 30),
    (0x31, Sender::NetshimOnControl, 2, 30),
    (0x32, Sender::NetshimOnControl, 0, 0),
    (0x33, Sender::NetshimOnControl, 4, 4),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sender {
    NetshimOpening,
    RelayOpening,
    RelayOnControl,
    NetshimOnControl,
}

fn framing(reader: Sender, bytes: [u8; frame::HEADER_LENGTH]) -> Result<usize, FramingError> {
    match reader {
        Sender::NetshimOpening => NetshimOpen::header(bytes).map(|header| header.length()),
        Sender::RelayOpening => RelayOpen::header(bytes).map(|header| header.length()),
        Sender::RelayOnControl => RelayControl::header(bytes).map(|header| header.length()),
        Sender::NetshimOnControl => NetshimControl::header(bytes).map(|header| header.length()),
    }
}

/// Each reader accepts its own kinds at the lengths the format allows, and
/// nothing else. An untrusted pod controls these bytes, so nothing else may
/// pass as a frame.
#[test]
fn framing_is_read_exactly_where_the_format_has_it() {
    // The relay sizes its buffer for a frame from this constant.
    let longest = KINDS.iter().map(|(.., greatest)| *greatest).max();
    assert_eq!(
        Some(frame::MAXIMUM_LENGTH),
        longest.map(|fields| frame::HEADER_LENGTH + fields)
    );
    for reader in [
        Sender::NetshimOpening,
        Sender::RelayOpening,
        Sender::RelayOnControl,
        Sender::NetshimOnControl,
    ] {
        for (number, sender, least, greatest) in KINDS {
            for length in [least.saturating_sub(1), least, greatest, greatest + 1] {
                let length = u16::try_from(length).unwrap_or(u16::MAX);
                let [high, low] = length.to_be_bytes();
                let expected = if sender != reader {
                    Err(FramingError::Misplaced { number })
                } else if (least..=greatest).contains(&usize::from(length)) {
                    Ok(usize::from(length))
                } else {
                    Err(FramingError::Length { number, length })
                };
                assert_eq!(
                    framing(reader, [1, number, high, low]),
                    expected,
                    "{reader:?} reading kind {number:#04x}, length {length}"
                );
            }
        }
        for (bytes, expected) in [
            ([0, 0x01, 0, 7], FramingError::Version { number: 0 }),
            ([2, 0x01, 0, 7], FramingError::Version { number: 2 }),
            ([1, 0x7f, 0, 0], FramingError::Kind { number: 0x7f }),
            ([1, 0x4f, 0, 0], FramingError::Misplaced { number: 0x4f }),
        ] {
            assert_eq!(
                framing(reader, bytes),
                Err(expected),
                "{reader:?} reading {bytes:?}"
            );
        }
    }
}

/// Frames whose framing is good and whose fields are not. Each must be refused
/// as a field error, not a framing error, because that is what lets a control
/// connection carry on to its next message. A caller that passes the wrong
/// number of bytes gets an error of its own, since it cannot carry on.
#[test]
fn fields_that_do_not_read() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for (what, framing, fields) in [
        (
            "a name that runs past the frame",
            [1, 0x10, 0, 3],
            b"\x06st".as_slice(),
        ),
        ("bytes after the last field", [1, 0x10, 0, 5], b"\x02stab"),
        (
            "a name that leads out of its directory",
            [1, 0x10, 0, 3],
            b"\x02..",
        ),
        ("a reserved name", [1, 0x10, 0, 8], b"\x07ingress"),
        (
            "fewer bytes than the framing said",
            [1, 0x10, 0, 7],
            b"\x06strea",
        ),
        (
            "more bytes than the framing said",
            [1, 0x10, 0, 7],
            b"\x06streams",
        ),
    ] {
        writeln!(
            outcomes,
            "{what}: {:?}",
            RelayOpen::header(framing)?.fields(fields)
        )?;
    }
    for (what, framing, fields) in [
        (
            "a port of 0",
            [1, 0x01, 0, 7],
            b"\xf0\x00\x00\x07\x00\x00\x00".as_slice(),
        ),
        (
            "a looked-up name with a capital",
            [1, 0x01, 0, 10],
            b"\xf0\x00\x00\x07\x01\xbb\x03Git",
        ),
        (
            "a byte after a dialed connection's fields",
            [1, 0x01, 0, 8],
            b"\xf0\x00\x00\x07\x01\xbb\x00\x00",
        ),
        (
            "a pod's name that leads out of its directory",
            [1, 0x02, 0, 10],
            b"\x06stream\x02..",
        ),
    ] {
        writeln!(
            outcomes,
            "{what}: {:?}",
            NetshimOpen::header(framing)?.fields(fields)
        )?;
    }
    writeln!(
        outcomes,
        "a byte after the relay's control message: {:?}",
        RelayControl::header([1, 0x21, 0, 5])?.fields(b"\x01a\x01bc")
    )?;
    writeln!(
        outcomes,
        "a byte after netshim's control message: {:?}",
        NetshimControl::header([1, 0x30, 0, 3])?.fields(b"\x01ab")
    )?;
    assert_snapshot!(outcomes, @"
    a name that runs past the frame: Err(Short)
    bytes after the last field: Err(Excess)
    a name that leads out of its directory: Err(Name(Invalid { maximum: 29 }))
    a reserved name: Err(Name(Reserved))
    fewer bytes than the framing said: Err(Length)
    more bytes than the framing said: Err(Length)
    a port of 0: Err(Zero)
    a looked-up name with a capital: Err(Hostname(HostnameError))
    a byte after a dialed connection's fields: Err(Excess)
    a pod's name that leads out of its directory: Err(Name(Invalid { maximum: 63 }))
    a byte after the relay's control message: Err(Excess)
    a byte after netshim's control message: Err(Excess)
    ");
    Ok(())
}
