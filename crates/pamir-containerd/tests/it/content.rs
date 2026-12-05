use std::{collections::BTreeMap, fmt::Write};

use insta::{assert_snapshot, with_settings};
use pamir_containerd::{
    api::containerd::services::content::v1::{
        AbortRequest, ListStatusesRequest, ReadContentRequest, WriteAction, WriteContentRequest,
    },
    client::Namespaced,
    content::{Writer, read_whole},
    failure::failure,
};
use pamir_image_store::{
    lease::LeaseId,
    record::{Algorithm, Digest},
};
use prost::bytes::Bytes;
use tokio_stream::once;
use tonic::Status;

use crate::{Outcome, Rig, held, namespace, uploading};

/// The references of a namespace's uploads.
async fn uploads(calls: &Namespaced) -> Result<Vec<String>, Status> {
    let statuses = calls
        .content()
        .list_statuses(ListStatusesRequest::default())
        .await?
        .into_inner()
        .statuses;
    Ok(statuses.into_iter().map(|status| status.r#ref).collect())
}

/// A blob is written a piece at a time and committed under the digest its
/// writer computed. It is read back whole to a bound, or as a stream from
/// any offset. A blob named by its SHA-512 digest is checked against that
/// digest: containerd hashes the bytes again under the digest's algorithm
/// when they are committed.
#[tokio::test]
async fn a_blob_written_is_read_back() -> Outcome {
    let rig = Rig::start().await?;
    let calls = rig.containerd.namespace(&namespace("web")?);
    let leased = calls.leased(&uploading(&calls, "app").await?);
    let mut outcomes = String::new();

    let mut writer = Writer::open(&leased, "upload-1").await?;
    writer.write(Bytes::from_static(b"hello, ")).await?;
    writer.write(Bytes::from_static(b"store")).await?;
    writeln!(outcomes, "written: {} bytes", writer.offset())?;
    let digest = Digest::of(b"hello, store");
    let committed = writer.commit(&digest, BTreeMap::new()).await?;
    writeln!(outcomes, "committed: {committed:?}")?;

    let whole = read_whole(&calls, &digest, 12).await?;
    writeln!(
        outcomes,
        "read whole: {:?}",
        String::from_utf8_lossy(&whole)
    )?;
    let bounded = read_whole(&calls, &digest, 11).await;
    writeln!(
        outcomes,
        "read to a bound of 11: {}",
        bounded.err().ok_or("read")?
    )?;

    // A message's offset counts from the read's first byte.
    let mut stream = calls
        .without_deadline()
        .content()
        .read(ReadContentRequest {
            digest: digest.to_string(),
            offset: 7,
            size: 0,
        })
        .await?
        .into_inner();
    while let Some(message) = stream.message().await? {
        writeln!(
            outcomes,
            "read from 7: {:?} at {}",
            String::from_utf8_lossy(&message.data),
            message.offset
        )?;
    }

    let mut writer = Writer::open(&leased, "upload-sha512").await?;
    writer.write(Bytes::from_static(b"hello, SHA-512")).await?;
    let sha512 = Algorithm::Sha512.digest(b"hello, SHA-512");
    let committed = writer.commit(&sha512, BTreeMap::new()).await?;
    let whole = read_whole(&calls, &sha512, 14).await?;
    writeln!(
        outcomes,
        "committed under SHA-512: {committed:?}, read whole: {:?}",
        String::from_utf8_lossy(&whole)
    )?;

    // containerd keeps an upload whose commit it refused for the digest. The
    // writer gives the upload up, so none is left.
    let mut writer = Writer::open(&leased, "upload-2").await?;
    writer.write(Bytes::from_static(b"other bytes")).await?;
    let wrong = writer
        .commit(&Digest::of(b"another"), BTreeMap::new())
        .await;
    writeln!(
        outcomes,
        "a commit under a wrong digest: {:?}",
        wrong.map_err(|status| (status.code(), status.message().to_owned()))
    )?;
    writeln!(outcomes, "uploads: {:?}", uploads(&calls).await?)?;

    // An upload has one writer at a time.
    let writer = Writer::open(&leased, "upload-3").await?;
    let second = Writer::open(&leased, "upload-3").await;
    writeln!(
        outcomes,
        "a second writer of an upload: {:?}",
        second.map(|_| "opened").map_err(|status| (
            status.code(),
            failure(&status),
            status.message().to_owned()
        ))
    )?;
    writeln!(outcomes, "uploads: {:?}", uploads(&calls).await?)?;
    writer.abort().await?;
    writeln!(
        outcomes,
        "uploads after one is given up: {:?}",
        uploads(&calls).await?
    )?;
    let again = calls
        .content()
        .abort(AbortRequest {
            r#ref: "upload-3".to_owned(),
        })
        .await;
    writeln!(
        outcomes,
        "an upload given up again: {:?}",
        again.map_err(|status| (status.code(), status.message().to_owned()))
    )?;

    let missing: LeaseId = "pamir-test-not-there".parse()?;
    let unleased = Writer::open(&calls.leased(&missing), "upload-4").await;
    writeln!(
        outcomes,
        "a writer under a lease that is not there: {:?}",
        unleased
            .map(|_| "opened")
            .map_err(|status| (status.code(), status.message().to_owned()))
    )?;

    // containerd says how long the upload has been locked, and since when.
    with_settings!({filters => vec![(r"locked for \S+ \(since [^)]*\)", "locked for [time] (since [time])")]}, {
        assert_snapshot!(outcomes, @r#"
        written: 12 bytes
        committed: Written
        read whole: "hello, store"
        read to a bound of 11: the blob has 12 bytes, and at most 11 are read whole
        read from 7: "store" at 0
        committed under SHA-512: Written, read whole: "hello, SHA-512"
        a commit under a wrong digest: Err((FailedPrecondition, "unexpected commit digest sha256:a3ead5eedad5df82318c51685dbc1c147a36d1ff8584fc82de6b08d0bf63a795, expected sha256:ae448ac86c4e8e4dec645729708ef41873ae79c6dff84eff73360989487f08e5: failed precondition"))
        uploads: []
        a second writer of an upload: Err((Unavailable, Unknown, "ref pamir-web/1/upload-3 locked for [time] (since [time]): unavailable"))
        uploads: ["upload-3"]
        uploads after one is given up: []
        an upload given up again: Err((NotFound, "reference upload-3: not found"))
        a writer under a lease that is not there: Err((NotFound, "lease does not exist: not found"))
        "#);
    });
    Ok(())
}

/// containerd answers for a blob by its digest alone, and three of its
/// answers would each put a blob in a repository whose pusher never had it.
/// The writer opens an upload with no digest, so it meets only the second,
/// and reports it as containerd's answer and no more. The first and the
/// third are shown here with the call the writer never makes.
#[tokio::test]
async fn containerd_answers_for_a_blob_it_already_holds() -> Outcome {
    let rig = Rig::start().await?;
    let web = rig.containerd.namespace(&namespace("web")?);
    let other = rig.containerd.namespace(&namespace("other")?);
    let mut outcomes = String::new();

    let mut writer = Writer::open(&web.leased(&uploading(&web, "app").await?), "upload-1").await?;
    writer.write(Bytes::from_static(b"a layer")).await?;
    let digest = Digest::of(b"a layer");
    writer.commit(&digest, BTreeMap::new()).await?;

    // containerd answers the call with its answer to the first message, so a
    // first message it refuses fails the call itself.
    let refused = web
        .without_deadline()
        .content()
        .write(once(WriteContentRequest {
            action: WriteAction::Stat.into(),
            r#ref: "upload-2".to_owned(),
            expected: digest.to_string(),
            ..WriteContentRequest::default()
        }))
        .await;
    writeln!(
        outcomes,
        "a writer opened under a digest its namespace holds: the call fails with {:?}",
        refused
            .err()
            .map(|status| (status.code(), status.message().to_owned()))
    )?;

    let lease = uploading(&web, "another-app").await?;
    let mut writer = Writer::open(&web.leased(&lease), "upload-3").await?;
    writer.write(Bytes::from_static(b"not that layer")).await?;
    let committed = writer.commit(&digest, BTreeMap::new()).await?;
    let leased = held(&web, &lease).await?;
    writeln!(
        outcomes,
        "a commit that names such a digest, with other bytes: {committed:?}, and its lease holds {leased:?}"
    )?;

    // An upload opened under a digest, as the registry never opens one.
    let shared = other
        .without_deadline()
        .content()
        .write(once(WriteContentRequest {
            action: WriteAction::Stat.into(),
            r#ref: "upload-2".to_owned(),
            expected: digest.to_string(),
            ..WriteContentRequest::default()
        }))
        .await?
        .into_inner()
        .message()
        .await?
        .ok_or("no answer")?;
    writeln!(
        outcomes,
        "a writer opened under a digest another namespace holds: at byte {}, with none sent",
        shared.offset
    )?;

    // With no digest named, the same bytes are written again, and this
    // namespace then holds them by its own pusher's hand.
    let mut writer =
        Writer::open(&other.leased(&uploading(&other, "app").await?), "upload-4").await?;
    writeln!(
        outcomes,
        "a writer opened with no digest: at byte {}",
        writer.offset()
    )?;
    writer.write(Bytes::from_static(b"a layer")).await?;
    let committed = writer.commit(&digest, BTreeMap::new()).await?;
    writeln!(outcomes, "its commit: {committed:?}")?;

    assert_snapshot!(outcomes, @r#"
    a writer opened under a digest its namespace holds: the call fails with Some((AlreadyExists, "content sha256:e28d98ac666afd34f089b971a663264d54d67a60ddc82996d48d8f3c204eb75f: already exists"))
    a commit that names such a digest, with other bytes: AlreadyThere, and its lease holds []
    a writer opened under a digest another namespace holds: at byte 7, with none sent
    a writer opened with no digest: at byte 0
    its commit: Written
    "#);
    Ok(())
}

/// An upload outlives containerd, and a writer does not. A write made after
/// containerd went may or may not have been taken, so the upload is opened
/// again by its reference, at the byte containerd holds.
#[tokio::test]
async fn an_upload_is_opened_again_after_containerd_was_away() -> Outcome {
    let mut rig = Rig::start().await?;
    let calls = rig.containerd.namespace(&namespace("web")?);
    // The upload is under a lease, so that the collection containerd runs
    // soon after it starts keeps it.
    let leased = calls.leased(&uploading(&calls, "app").await?);
    let mut outcomes = String::new();

    let mut writer = Writer::open(&leased, "upload-1").await?;
    writer.write(Bytes::from_static(b"hello, ")).await?;
    rig.stop().await?;
    let cut = writer.write(Bytes::from_static(b"store")).await;
    writeln!(
        outcomes,
        "a write with containerd gone: {:?}",
        cut.as_ref().map_err(failure).err()
    )?;

    rig.resume().await?;
    let mut writer = Writer::open(&leased, "upload-1").await?;
    writeln!(outcomes, "opened again: at byte {}", writer.offset())?;
    writer.write(Bytes::from_static(b"store")).await?;
    let committed = writer
        .commit(&Digest::of(b"hello, store"), BTreeMap::new())
        .await?;
    writeln!(outcomes, "committed: {committed:?}")?;

    assert_snapshot!(outcomes, @"
    a write with containerd gone: Some(Unknown)
    opened again: at byte 7
    committed: Written
    ");
    Ok(())
}

/// A stream that nobody reads holds no other stream up. Three readers each
/// stop after their first message with more than 1 MiB still to come. Together
/// they leave more waiting than a connection's usual window allows: hyper
/// opens a stream's window to 2 MiB and a connection's window to 5 MiB. A
/// fourth reader still reads its blob to the end.
#[tokio::test]
async fn a_reader_that_stops_holds_no_other_up() -> Outcome {
    let rig = Rig::start().await?;
    let calls = rig.containerd.namespace(&namespace("web")?);
    let blob = Bytes::from(vec![7; 3 << 20]);
    let digest = Digest::of(&blob);
    let mut writer =
        Writer::open(&calls.leased(&uploading(&calls, "app").await?), "upload-1").await?;
    writer.write(blob).await?;
    writer.commit(&digest, BTreeMap::new()).await?;
    let read = ReadContentRequest {
        digest: digest.to_string(),
        offset: 0,
        size: 0,
    };

    let mut stopped = Vec::new();
    for _ in 0..3 {
        let mut stream = calls
            .without_deadline()
            .content()
            .read(read.clone())
            .await?
            .into_inner();
        stream.message().await?;
        stopped.push(stream);
    }

    let mut stream = calls
        .without_deadline()
        .content()
        .read(read)
        .await?
        .into_inner();
    let mut bytes = 0;
    while let Some(message) = stream.message().await? {
        bytes += message.data.len();
    }
    assert_snapshot!(format!("the fourth reader read {bytes} bytes"), @"the fourth reader read 3145728 bytes");
    Ok(())
}
