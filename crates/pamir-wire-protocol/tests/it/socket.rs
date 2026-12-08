use std::{error::Error, fmt::Write as _, net::Ipv4Addr};

use insta::assert_snapshot;
use pamir_wire_protocol::{
    frame::{NetshimControl, NetshimOpen, RelayControl, RelayOpen, Version},
    socket::{FRAME_DEADLINE, ReadFrameError, read_frame},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::Instant,
};

/// A frame of each group, read off a socket that holds more bytes after it,
/// as a delivery holds a stamp and a program's bytes after its frame: the
/// reader takes the frame and leaves every byte after it.
#[tokio::test]
async fn a_frame_is_read_and_no_byte_past_it() -> Result<(), Box<dyn Error>> {
    let (mut writer, mut reader) = UnixStream::pair()?;
    let mut bytes = Vec::new();
    NetshimOpen::EgressProxy {
        address: Ipv4Addr::new(240, 0, 0, 7),
        port: 443.try_into()?,
        name: Some("example.com".parse()?),
    }
    .write(Version::One, &mut bytes);
    RelayOpen::Listener {
        listener: "stream".parse()?,
    }
    .write(Version::One, &mut bytes);
    RelayControl::UpstreamPodAdd {
        upstream: "stream".parse()?,
        pod: "ws-3".parse()?,
    }
    .write(Version::One, &mut bytes);
    NetshimControl::ListenersReported.write(Version::One, &mut bytes);
    bytes.extend_from_slice(b"what follows");
    writer.write_all(&bytes).await?;
    drop(writer);

    let deadline = Instant::now() + FRAME_DEADLINE;
    let mut read = String::new();
    let (header, fields) = read_frame(&reader, NetshimOpen::header, Some(deadline)).await?;
    writeln!(read, "{:?}", header.fields(fields.as_slice())?)?;
    let (header, fields) = read_frame(&reader, RelayOpen::header, Some(deadline)).await?;
    writeln!(read, "{:?}", header.fields(fields.as_slice())?)?;
    let (header, fields) = read_frame(&reader, RelayControl::header, Some(deadline)).await?;
    writeln!(read, "{:?}", header.fields(fields.as_slice())?)?;
    let (header, fields) = read_frame(&reader, NetshimControl::header, Some(deadline)).await?;
    writeln!(read, "{:?}", header.fields(fields.as_slice())?)?;
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).await?;
    writeln!(read, "{}", String::from_utf8_lossy(&rest))?;
    assert_snapshot!(read, @r#"
    EgressProxy { address: 240.0.0.7, port: 443, name: Some(Hostname("example.com")) }
    Listener { listener: SocketName("stream") }
    UpstreamPodAdd { upstream: SocketName("stream"), pod: PodName("ws-3") }
    ListenersReported
    what follows
    "#);
    Ok(())
}

/// A frame that does not come by its deadline gives up: from a peer that sends
/// nothing, and from one that sends half a frame. A peer that closes part way
/// through a frame ends it at once.
#[tokio::test(start_paused = true)]
async fn a_frame_that_does_not_come_closes_its_connection() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    let (silent, reader) = UnixStream::pair()?;
    let deadline = Instant::now() + FRAME_DEADLINE;
    let outcome = read_frame(&reader, RelayOpen::header, Some(deadline)).await;
    writeln!(outcomes, "nothing sent: {outcome:?}")?;

    let (mut halting, reader) = UnixStream::pair()?;
    halting.write_all(&[1, 0x10, 0, 7, 6, b's']).await?;
    let deadline = Instant::now() + FRAME_DEADLINE;
    let outcome = read_frame(&reader, RelayOpen::header, Some(deadline)).await;
    writeln!(outcomes, "half a frame: {outcome:?}")?;

    drop(halting);
    let (mut closing, reader) = UnixStream::pair()?;
    closing.write_all(&[1, 0x10, 0, 7, 6, b's']).await?;
    drop(closing);
    let deadline = Instant::now() + FRAME_DEADLINE;
    let outcome = read_frame(&reader, RelayOpen::header, Some(deadline)).await;
    writeln!(outcomes, "closed within a frame: {outcome:?}")?;
    drop(silent);
    assert_snapshot!(outcomes, @"
    nothing sent: Err(TimedOut)
    half a frame: Err(TimedOut)
    closed within a frame: Err(Ended)
    ");
    Ok(())
}

/// A header that does not read is an error of the reader: the reader no longer
/// knows where the next frame begins. Fields that do not read are read off the
/// socket whole, and the header's `fields` gives their error. The next frame
/// can still be found.
#[tokio::test]
async fn a_frame_that_does_not_read_is_told_apart() -> Result<(), Box<dyn Error>> {
    let (mut writer, reader) = UnixStream::pair()?;
    let deadline = Instant::now() + FRAME_DEADLINE;
    let mut outcomes = String::new();

    writer.write_all(&[1, 0x01, 0, 7]).await?;
    let outcome = read_frame(&reader, RelayOpen::header, Some(deadline)).await;
    writeln!(
        outcomes,
        "a frame of another group: {}",
        outcome
            .err()
            .map_or(String::new(), |error: ReadFrameError| error.to_string())
    )?;

    let (mut writer, reader) = UnixStream::pair()?;
    writer
        .write_all(&[1, 0x10, 0, 2, 1, b'S', 1, 0x11, 0, 0])
        .await?;
    let (header, fields) = read_frame(&reader, RelayOpen::header, Some(deadline)).await?;
    writeln!(
        outcomes,
        "a name that does not read: {:?}",
        header.fields(fields.as_slice())
    )?;
    let (header, fields) = read_frame(&reader, RelayOpen::header, Some(deadline)).await?;
    writeln!(
        outcomes,
        "the next frame: {:?}",
        header.fields(fields.as_slice())
    )?;
    drop(writer);
    assert_snapshot!(outcomes, @"
    a frame of another group: frame kind 0x01 is not expected here
    a name that does not read: Err(Name(Invalid { maximum: 29 }))
    the next frame: Ok(Control)
    ");
    Ok(())
}
