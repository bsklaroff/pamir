use std::{
    fmt::{self, Write},
    time::Duration,
};

use insta::assert_snapshot;
use pamir_containerd::{
    api::containerd::services::{
        events::v1::{PublishRequest, SubscribeRequest},
        images::v1::{GetImageRequest, ListImagesRequest},
    },
    content::Writer,
    failure::failure,
};
use prost_types::Any;
use tokio::{
    spawn,
    time::{sleep, timeout},
};
use tonic::Status;

use crate::{Outcome, Rig, namespace, until};

/// The deadline of the test's client.
const DEADLINE: Duration = Duration::from_millis(500);

/// A failed call is one of three kinds of failure, and a caller may do
/// something different with each. A call containerd refused has an outcome.
/// A call made while containerd was not there did nothing. A call cut short
/// by its deadline or by containerd's end may have been carried out. So may
/// a call whose answer was longer than the client takes. tonic refuses the
/// answer with `OutOfRange`, and containerd sends that code only as a
/// refusal.
///
/// The deadline holds a whole answer. It ends a call that is never answered,
/// and also a stream that began and then stopped. The test's client has a
/// deadline of half a second. Against a real containerd the test waits out
/// that deadline three times, and then for four deadlines, and takes four
/// seconds.
#[tokio::test]
async fn a_failed_call_is_one_of_three_kinds() -> Outcome {
    let mut rig = Rig::start().await?;
    let client = rig.client(DEADLINE);
    let calls = client.namespace(&namespace("web")?);
    let mut outcomes = String::new();

    let refused = calls
        .images()
        .get(GetImageRequest {
            name: "app:1".to_owned(),
        })
        .await;
    let refused = refused.err().ok_or("answered")?;
    tell(&mut outcomes, "a record that is not there", &refused)?;
    writeln!(outcomes, "  {:?}", refused.message())?;

    // tonic refuses a message longer than its client takes, as soon as it
    // reads the message's length.
    rig.proxy.answer_too_long_once("Version/Version");
    let too_long = client.version().version(()).await;
    tell(
        &mut outcomes,
        "an answer longer than the client takes",
        &too_long.err().ok_or("answered")?,
    )?;

    rig.proxy.hang("Images/List");
    // Against a real containerd, this waits out the deadline on the wall
    // clock.
    let late = calls.images().list(ListImagesRequest::default()).await;
    tell(
        &mut outcomes,
        "a call never answered",
        &late.err().ok_or("answered")?,
    )?;

    // A writer's stream has no deadline, and each of its answers has one.
    // Against a real containerd, this waits out the deadline on the wall
    // clock.
    rig.proxy.hang("Content/Write");
    let unwritten = Writer::open(&calls, "upload-1").await;
    tell(
        &mut outcomes,
        "a writer never answered",
        &unwritten.err().ok_or("answered")?,
    )?;

    // containerd answers a subscription with its first event, and no client
    // can tell when the subscription is in place. Events are published until
    // the answer begins, and then none.
    let mut events = calls.events();
    let subscribing = spawn(async move { events.subscribe(SubscribeRequest::default()).await });
    while !subscribing.is_finished() {
        calls
            .events()
            .publish(PublishRequest {
                topic: "/test/event".to_owned(),
                event: Some(Any::default()),
            })
            .await?;
        // Against a real containerd, this sleeps on the wall clock.
        sleep(Duration::from_millis(10)).await;
    }
    let mut begun = subscribing.await??.into_inner();
    // Against a real containerd, this waits out the deadline on the wall
    // clock.
    let stopped = loop {
        match begun.message().await {
            Ok(Some(_)) => {}
            Ok(None) => return Err("the stream ended".into()),
            Err(status) => break status,
        }
    };
    // The client's timer and containerd's own end of the call race at the
    // deadline, and the code is `DeadlineExceeded` or `Cancelled` by which
    // comes first. Either is an unknown outcome.
    writeln!(
        outcomes,
        "a stream that began and then stopped: {:?}",
        failure(&stopped)
    )?;
    let mut subscription = client.subscription();
    // Against a real containerd, this waits four deadlines on the wall
    // clock.
    let waiting = timeout(
        DEADLINE * 4,
        subscription.subscribe(SubscribeRequest::default()),
    )
    .await;
    writeln!(
        outcomes,
        "a stream with no deadline, four deadlines on: {}",
        match waiting {
            Ok(Ok(_)) => "answered".to_owned(),
            Ok(Err(status)) => format!("refused with {:?}", status.code()),
            Err(_) => "waiting".to_owned(),
        }
    )?;

    // containerd ends with a call in flight: the proxy still holds
    // `Images/List`, so containerd never sees the call. The call is made by
    // a client with a program's deadline, so that containerd's end cuts it
    // short first.
    let held = rig.proxy.calls().len();
    let mut images = rig.containerd.namespace(&namespace("web")?).images();
    let in_flight = spawn(async move { images.list(ListImagesRequest::default()).await });
    until(|| {
        rig.proxy
            .calls()
            .iter()
            .skip(held)
            .any(|called| called.method == "Images/List")
    })
    .await;
    rig.stop().await?;
    tell(
        &mut outcomes,
        "a call containerd ended under",
        &in_flight.await?.err().ok_or("answered")?,
    )?;

    let away = calls.images().list(ListImagesRequest::default()).await;
    tell(
        &mut outcomes,
        "a call while containerd is away",
        &away.err().ok_or("answered")?,
    )?;

    rig.proxy.release("Images/List");
    rig.resume().await?;
    let back = calls.images().list(ListImagesRequest::default()).await;
    writeln!(
        outcomes,
        "the next call: {:?}",
        back.map(|_| "answered").map_err(|status| status.code())
    )?;

    assert_snapshot!(outcomes, @r#"
    a record that is not there: NotFound, Refused
      "image \"app:1\": not found"
    an answer longer than the client takes: OutOfRange, Unknown
    a call never answered: Cancelled, Unknown
    a writer never answered: DeadlineExceeded, Unknown
    a stream that began and then stopped: Unknown
    a stream with no deadline, four deadlines on: waiting
    a call containerd ended under: Unknown, Unknown
    a call while containerd is away: Unavailable, NotThere
    the next call: Ok("answered")
    "#);
    Ok(())
}

/// Writes the code of a failed call's status, and which failure it is.
fn tell(outcomes: &mut String, call: &str, status: &Status) -> fmt::Result {
    writeln!(
        outcomes,
        "{call}: {:?}, {:?}",
        status.code(),
        failure(status)
    )
}

/// A status that containerd sent tells by its code whether containerd acted.
/// Most codes are refusals. A few say that the call was cut short, and
/// containerd sends those too: for a deadline it saw pass, and while it
/// shuts down. tonic makes no failure with the code `Ok`, and the code is
/// unknown only so that the match is whole.
#[test]
fn a_status_containerd_sent_tells_by_its_code() -> Outcome {
    let mut outcomes = String::new();
    for status in [
        Status::not_found("image \"app:1\": not found"),
        Status::already_exists("snapshot \"layer\": already exists"),
        Status::failed_precondition("namespace is required"),
        Status::deadline_exceeded("context deadline exceeded"),
        Status::unavailable("ref upload-1 locked"),
        Status::cancelled("context canceled"),
        Status::out_of_range("read past object length 12 bytes"),
        Status::ok(""),
    ] {
        writeln!(outcomes, "{:?}: {:?}", status.code(), failure(&status))?;
    }
    assert_snapshot!(outcomes, @"
    NotFound: Refused
    AlreadyExists: Refused
    FailedPrecondition: Refused
    DeadlineExceeded: Unknown
    Unavailable: Unknown
    Cancelled: Unknown
    OutOfRange: Refused
    Ok: Unknown
    ");
    Ok(())
}
