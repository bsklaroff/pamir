use std::{fmt::Write, time::Duration};

use insta::assert_snapshot;
use pamir_containerd::{
    api::containerd::{
        services::images::v1::{CreateImageRequest, Image, ImageCreate, ListImagesRequest},
        types::{Descriptor, Envelope},
    },
    client::Namespaced,
    failure::failure,
    follow::{Followed, follow},
};
use pamir_image_store::record::Digest;
use prost::Message;
use tokio::time::sleep;
use tonic::{Code, Status};

use crate::{Outcome, Rig, namespace, until};

/// Makes an image record, as another client of containerd would.
async fn make_image(calls: &Namespaced, name: &str) -> Result<(), Status> {
    calls
        .images()
        .create(CreateImageRequest {
            image: Some(Image {
                name: name.to_owned(),
                target: Some(Descriptor {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
                    digest: Digest::of(name.as_bytes()).to_string(),
                    size: 1,
                    ..Descriptor::default()
                }),
                ..Image::default()
            }),
            ..CreateImageRequest::default()
        })
        .await?;
    Ok(())
}

/// The names of a namespace's image records. A reader makes this listing
/// when the follower says it is live.
async fn listing(calls: &Namespaced) -> Result<Vec<String>, Status> {
    let images = calls
        .images()
        .list(ListImagesRequest::default())
        .await?
        .into_inner()
        .images;
    Ok(images.into_iter().map(|image| image.name).collect())
}

/// Says in a line what the follower told its reader. An event is the making
/// of an image's record, and the line names the record.
fn told(followed: Option<Followed>) -> String {
    match followed {
        Some(Followed::Live) => "live".to_owned(),
        Some(Followed::Lost(reason)) => format!("lost: {:?}", failure(&reason)),
        Some(Followed::Event(event)) => {
            let body = event.event.unwrap_or_default();
            match ImageCreate::decode(body.value.as_slice()) {
                Ok(made) => format!("event {} of {}", event.topic, made.name),
                Err(error) => format!("event {} that does not read: {error}", event.topic),
            }
        }
        None => "ended".to_owned(),
    }
}

/// The reader's side of following, through a restart of containerd.
///
/// Nothing is said until a subscription is proved live. A record another
/// client makes then arrives as an event. When containerd ends the follower
/// says so, and a record made before its next subscription is in place
/// arrives as no event: the listing the reader makes at the next `live` has
/// it.
#[tokio::test]
async fn a_follower_says_live_and_lost() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let filters = vec![
        "topic==\"/images/create\"".to_owned(),
        "topic==\"/images/delete\"".to_owned(),
    ];
    let mut outcomes = String::new();

    // A record made before anyone follows is in the first listing.
    make_image(&calls, "app:1").await?;
    let mut followed = follow(&rig.containerd, &web, filters);
    writeln!(outcomes, "{}", told(followed.recv().await))?;
    writeln!(outcomes, "listing: {:?}", listing(&calls).await?)?;

    make_image(&calls, "app:2").await?;
    writeln!(outcomes, "{}", told(followed.recv().await))?;

    rig.stop().await?;
    writeln!(outcomes, "{}", told(followed.recv().await))?;

    // containerd is back, and the proxy holds the follower's next
    // subscription while another client makes a record.
    rig.proxy.hang("Events/Subscribe");
    let before = rig.proxy.calls().len();
    rig.resume().await?;
    until(|| {
        rig.proxy
            .calls()
            .iter()
            .skip(before)
            .any(|called| called.method == "Events/Subscribe")
    })
    .await;
    make_image(&calls, "app:3").await?;
    rig.proxy.release("Events/Subscribe");
    writeln!(outcomes, "{}", told(followed.recv().await))?;
    writeln!(outcomes, "listing: {:?}", listing(&calls).await?)?;

    // The record made in the gap came as no event: the next thing told is
    // the record made later.
    make_image(&calls, "app:4").await?;
    writeln!(outcomes, "{}", told(followed.recv().await))?;

    assert_snapshot!(outcomes, @r#"
    live
    listing: ["app:1"]
    event /images/create of app:2
    lost: Unknown
    live
    listing: ["app:1", "app:2", "app:3"]
    event /images/create of app:4
    "#);
    Ok(())
}

/// A subscription is live once an event has arrived on it, and not when it
/// was sent. The follower's markers are held here, so nothing is told until
/// another client's event arrives, and that event is told after `live`.
///
/// containerd may not have the subscription in place when a record is made,
/// and no client can tell. A record is therefore made again until the
/// follower says it is live. The proxy records the events it passed back,
/// so the test knows which one proved the subscription. Against a real
/// containerd each round waits 10 milliseconds on the wall clock.
#[tokio::test]
async fn a_subscription_is_live_once_an_event_arrives() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    rig.proxy.hang("Events/Publish");
    let mut followed = follow(
        &rig.containerd,
        &web,
        vec!["topic==\"/images/create\"".to_owned()],
    );
    until(|| {
        rig.proxy.subscribers() == 1
            && rig
                .proxy
                .calls()
                .iter()
                .any(|called| called.method == "Events/Publish")
    })
    .await;
    writeln!(
        outcomes,
        "told with the subscription sent and no event back: {:?}",
        followed.try_recv().is_ok()
    )?;

    let mut made = Vec::new();
    let first = loop {
        if let Ok(first) = followed.try_recv() {
            break first;
        }
        let name = format!("app:{}", made.len() + 1);
        make_image(&calls, &name).await?;
        made.push(name);
        sleep(Duration::from_millis(10)).await;
    };
    writeln!(outcomes, "{}", told(Some(first)))?;
    // A record made after `live`, so that a follower that dropped the event
    // that proved the subscription tells this one next. The event that
    // proved it is the first the proxy passed back on it.
    make_image(&calls, "after").await?;
    let name = |event: Envelope| {
        ImageCreate::decode(event.event.unwrap_or_default().value.as_slice()).map(|made| made.name)
    };
    let proving = rig
        .proxy
        .events()
        .into_iter()
        .next()
        .map(name)
        .transpose()?;
    let told_next = match followed.recv().await {
        Some(Followed::Event(event)) => Some(name(event)?),
        Some(Followed::Live | Followed::Lost(_)) | None => None,
    };
    writeln!(
        outcomes,
        "then the event that proved the subscription, a record made while the markers were held: {}",
        told_next
            .as_ref()
            .is_some_and(|name| Some(name) == proving.as_ref() && made.contains(name))
    )?;
    rig.proxy.release("Events/Publish");

    assert_snapshot!(outcomes, @r#"
    told with the subscription sent and no event back: false
    live
    then the event that proved the subscription, a record made while the markers were held: true
    "#);
    Ok(())
}

/// A follower tells its reader why nothing arrives, goes on trying, and ends
/// when its reader is dropped.
///
/// containerd refuses the first two subscriptions here. The reader is told
/// so once, and the third subscription is live. The follower was given no
/// filters, so it tells every event, and none of its own markers.
#[tokio::test]
async fn a_follower_tells_why_and_ends_with_its_reader() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    rig.proxy
        .fail_once("Events/Subscribe", Code::PermissionDenied, "not for you");
    rig.proxy
        .fail_once("Events/Subscribe", Code::PermissionDenied, "not for you");
    let mut followed = follow(&rig.containerd, &web, Vec::new());
    writeln!(outcomes, "{}", told(followed.recv().await))?;
    writeln!(outcomes, "{}", told(followed.recv().await))?;

    make_image(&calls, "app:1").await?;
    writeln!(outcomes, "{}", told(followed.recv().await))?;

    writeln!(outcomes, "subscriptions: {}", rig.proxy.subscribers())?;
    drop(followed);
    until(|| rig.proxy.subscribers() == 0).await;
    writeln!(
        outcomes,
        "subscriptions with the reader dropped: {}",
        rig.proxy.subscribers()
    )?;

    assert_snapshot!(outcomes, @"
    lost: Refused
    live
    event /images/create of app:1
    subscriptions: 1
    subscriptions with the reader dropped: 0
    ");
    Ok(())
}
