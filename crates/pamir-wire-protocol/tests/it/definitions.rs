use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_wire_protocol::{
    definitions::{
        Definitions, EgressProxy, Listener, ListenerForm, Mode, Upstream, UpstreamShape,
    },
    frame::Version,
};

use crate::hex;

/// The exact bytes of a pod's definitions file, and the file read back.
#[test]
fn definitions_as_bytes() -> Result<(), Box<dyn Error>> {
    let mode = Mode::new(0o660).ok_or("a mode of permission bits")?;
    let definitions = Definitions::new(
        Some(EgressProxy {
            name_limit: 131_072.try_into()?,
        }),
        vec![
            Listener {
                name: "stream".parse()?,
                form: ListenerForm::Path,
            },
            Listener {
                name: "site".parse()?,
                form: ListenerForm::Port(8080.try_into()?),
            },
        ],
        vec![
            Upstream {
                name: "public".parse()?,
                shape: UpstreamShape::File,
                owner: 0,
                group: 0,
                mode,
            },
            Upstream {
                name: "api".parse()?,
                shape: UpstreamShape::FileAtStart,
                owner: 1000,
                group: 1000,
                mode,
            },
            Upstream {
                name: "workspaces".parse()?,
                shape: UpstreamShape::Directory,
                owner: 1000,
                group: 1000,
                mode,
            },
        ],
    )?;
    let mut bytes = Vec::new();
    definitions.write(Version::One, &mut bytes);
    assert_snapshot!(hex(&bytes), @"
    01 40 00 04 00 02 00 00 01 41 00 07 06 73 74 72
    65 61 6d 01 42 00 07 04 73 69 74 65 1f 90 01 43
    00 11 06 70 75 62 6c 69 63 00 00 00 00 00 00 00
    00 01 b0 01 44 00 0e 03 61 70 69 00 00 03 e8 00
    00 03 e8 01 b0 01 45 00 15 0a 77 6f 72 6b 73 70
    61 63 65 73 00 00 03 e8 00 00 03 e8 01 b0 01 4f
    00 00
    ");
    assert_eq!(Definitions::read(&bytes)?, definitions);

    // The reader's bounds on each frame must allow the shortest names and
    // the longest.
    let longest = Definitions::new(
        None,
        vec![
            Listener {
                name: "a".parse()?,
                form: ListenerForm::Path,
            },
            Listener {
                name: "a".repeat(29).parse()?,
                form: ListenerForm::Path,
            },
            Listener {
                name: "b".parse()?,
                form: ListenerForm::Port(8080.try_into()?),
            },
            Listener {
                name: "b".repeat(29).parse()?,
                form: ListenerForm::Port(8080.try_into()?),
            },
        ],
        [
            ("c", UpstreamShape::File),
            ("d", UpstreamShape::FileAtStart),
            ("e", UpstreamShape::Directory),
        ]
        .into_iter()
        .flat_map(|(letter, shape)| [(letter.to_owned(), shape), (letter.repeat(29), shape)])
        .map(|(name, shape)| {
            Ok(Upstream {
                name: name.parse()?,
                shape,
                owner: 1000,
                group: 1000,
                mode,
            })
        })
        .collect::<Result<Vec<Upstream>, Box<dyn Error>>>()?,
    )?;
    let mut bytes = Vec::new();
    longest.write(Version::One, &mut bytes);
    assert_eq!(Definitions::read(&bytes)?, longest);
    Ok(())
}

/// The reader refuses a whole file if netshim cannot act on any part of it, and
/// a file cut short at any byte.
#[test]
fn definitions_netshim_cannot_act_on_are_refused() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for (what, bytes) in [
        (
            "a second egress proxy",
            b"\x01\x40\x00\x04\x00\x02\x00\x00\x01\x40\x00\x04\x00\x02\x00\x00\x01\x4f\x00\x00"
                .as_slice(),
        ),
        (
            "a listener and an upstream under one name",
            b"\x01\x41\x00\x04\x03api\x01\x44\x00\x0e\x03api\x00\x00\x00\x00\x00\x00\x00\x00\x01\xb0\x01\x4f\x00\x00",
        ),
        (
            "a port of 0",
            b"\x01\x42\x00\x07\x04site\x00\x00\x01\x4f\x00\x00",
        ),
        (
            "a mode with more than permission bits",
            b"\x01\x43\x00\x0e\x03api\x00\x00\x00\x00\x00\x00\x00\x00\x0d\xb0\x01\x4f\x00\x00",
        ),
        (
            "a name repeated after another",
            b"\x01\x41\x00\x02\x01a\x01\x41\x00\x02\x01b\x01\x41\x00\x02\x01a\x01\x4f\x00\x00",
        ),
        (
            "a byte after a frame's fields",
            b"\x01\x41\x00\x05\x03apiz\x01\x4f\x00\x00",
        ),
        ("a frame after the last", b"\x01\x4f\x00\x00\x01\x4f\x00\x00"),
        ("no last frame", b"\x01\x41\x00\x04\x03api"),
    ] {
        writeln!(outcomes, "{what}: {:?}", Definitions::read(bytes))?;
    }
    assert_snapshot!(outcomes, @r#"
    a second egress proxy: Err(SecondEgressProxy { frame: 1 })
    a listener and an upstream under one name: Err(Duplicate { name: SocketName("api") })
    a port of 0: Err(Field { frame: 0, error: Zero })
    a mode with more than permission bits: Err(Field { frame: 0, error: Mode })
    a name repeated after another: Err(Duplicate { name: SocketName("a") })
    a byte after a frame's fields: Err(Field { frame: 0, error: Excess })
    a frame after the last: Err(AfterEnd)
    no last frame: Err(NoEnd)
    "#);

    let whole = b"\x01\x40\x00\x04\x00\x02\x00\x00\x01\x41\x00\x07\x06stream\x01\x4f\x00\x00";
    assert!(Definitions::read(whole).is_ok());
    for length in 0..whole.len() {
        assert!(
            Definitions::read(&whole[..length]).is_err(),
            "definitions cut to {length} bytes were read"
        );
    }
    Ok(())
}
