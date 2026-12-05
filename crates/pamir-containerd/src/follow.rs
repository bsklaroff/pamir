//! Following containerd's events across its restarts.
//!
//! containerd keeps no event for a subscriber that was away, and sends
//! nothing to say that a subscription is in place. A follower therefore
//! gives its reader three kinds of message. [`Followed::Live`] says a
//! subscription is in place, and that everything from then on will arrive.
//! The reader then lists containerd's current state once, and each event
//! after `Live` updates that state. [`Followed::Event`] is one event.
//! [`Followed::Lost`] says that nothing arrives until the next `Live`, and
//! why.
//!
//! A subscription is proved live by a marker: an event the follower
//! publishes through containerd. An event that arrives on a stream was
//! delivered to that stream's subscription, so the first event to arrive,
//! of any kind, proves the subscription. The follower passes that event on
//! after `Live`, unless it is a marker. Sending a subscription ahead of a
//! listing would not do. containerd works on the calls it holds at the same
//! time, so it may read the listing first, and an event between the two
//! would then be in neither.

use std::time::Duration;

use pamir_image_store::namespace::ContainerdNamespace;
use prost_types::Any;
use tokio::{
    pin, select, spawn,
    sync::mpsc::{self, error::TrySendError},
    time::sleep,
};
use tonic::{Status, Streaming};

use crate::{
    api::containerd::{
        services::events::v1::{PublishRequest, SubscribeRequest},
        types::Envelope,
    },
    client::Containerd,
};

/// The topic of a marker.
const MARKER_TOPIC: &str = "/pamir/marker";

/// The type a marker's body names. containerd does not know the type, and
/// passes the event on all the same.
const MARKER_TYPE: &str = "pamir.marker";

/// The first wait before a follower tries again: to publish a marker when
/// none has come back, and to subscribe after the stream ended.
const FIRST_WAIT: Duration = Duration::from_millis(100);

/// The longest such wait. Each wait is twice the one before it.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// The events a follower holds for a reader that has not taken them. Past
/// this count the follower gives the subscription up and says `Lost`, and
/// the reader lists containerd's current state again at the next `Live`.
/// containerd holds a subscriber's events in a queue with no bound, so a
/// follower that stopped reading would leave them to grow there.
const HELD: usize = 1024;

/// One message a follower gives its reader.
#[derive(Debug)]
pub enum Followed {
    /// A subscription is in place. Everything that happens from now on
    /// arrives as an event.
    Live,
    /// An event, as containerd sent it. Its body is still encoded.
    Event(Envelope),
    /// Nothing arrives until the next [`Followed::Live`]. The status is the
    /// reason: the stream's end, containerd's refusal of the subscription,
    /// or a reader that fell 1024 events behind. The follower goes on trying
    /// whatever the reason, and says `Lost` once for each run of failures.
    Lost(Status),
}

/// Follows the events that match containerd's `filters`, and every event
/// where there are none. The follower keeps following across every break,
/// and ends when its reader is dropped.
///
/// A break is a stream that ends or fails. A containerd that stops
/// answering and keeps its socket open breaks no stream, so the follower
/// stays live and says nothing. Every other call to that containerd ends at
/// its deadline.
///
/// The markers are published under `marker_namespace`. containerd asks that
/// an event name a namespace, and does not ask that the namespace exist.
pub fn follow(
    containerd: &Containerd,
    marker_namespace: &ContainerdNamespace,
    filters: Vec<String>,
) -> mpsc::Receiver<Followed> {
    let (followed, reader) = mpsc::channel(HELD);
    let follower = Follower {
        containerd: containerd.clone(),
        marker_namespace: marker_namespace.clone(),
        filters,
        followed,
    };
    spawn(async move {
        select! {
            () = follower.run() => {}
            () = follower.followed.closed() => {}
        }
    });
    reader
}

struct Follower {
    containerd: Containerd,
    marker_namespace: ContainerdNamespace,
    filters: Vec<String>,
    followed: mpsc::Sender<Followed>,
}

/// The reader is gone, and the follower ends.
struct ReaderGone;

impl Follower {
    /// Follows until the reader is gone.
    async fn run(&self) {
        let mut wait = FIRST_WAIT;
        // The reader has been told of the present run of failures.
        let mut told = false;
        loop {
            let reason = match self.subscribe().await {
                Ok((events, first)) => {
                    wait = FIRST_WAIT;
                    told = false;
                    match self.pass_on(events, first).await {
                        Ok(reason) => reason,
                        Err(ReaderGone) => return,
                    }
                }
                Err(reason) => reason,
            };
            if !told {
                if self.tell(Followed::Lost(reason)).await.is_err() {
                    return;
                }
                told = true;
            }
            sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    /// Subscribes, and returns the stream once an event has arrived on it,
    /// with that first event.
    async fn subscribe(&self) -> Result<(Streaming<Envelope>, Envelope), Status> {
        let mut filters = self.filters.clone();
        // No filter asks for every event, the markers among them. With any
        // filter, the markers have to be asked for too.
        if !filters.is_empty() {
            filters.push(format!("topic==\"{MARKER_TOPIC}\""));
        }
        let mut subscription = self.containerd.subscription();
        let subscribe = subscription.subscribe(SubscribeRequest { filters });
        pin!(subscribe);
        let mut events: Option<Streaming<Envelope>> = None;
        let mut wait = FIRST_WAIT;
        loop {
            {
                // The subscription is sent first. containerd may still act
                // on the marker first, and a marker published to no
                // subscriber is gone. So a marker is published again for as
                // long as no event has arrived.
                let round = async {
                    self.publish().await?;
                    sleep(wait).await;
                    Ok::<(), Status>(())
                };
                pin!(round);
                loop {
                    select! {
                        biased;
                        answer = &mut subscribe, if events.is_none() => {
                            events = Some(answer?.into_inner());
                        }
                        event = next(&mut events), if events.is_some() => {
                            let event = event?;
                            return events.map(|events| (events, event)).ok_or_else(ended);
                        }
                        published = &mut round => {
                            published?;
                            break;
                        }
                    }
                }
            }
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    async fn publish(&self) -> Result<(), Status> {
        self.containerd
            .namespace(&self.marker_namespace)
            .events()
            .publish(PublishRequest {
                topic: MARKER_TOPIC.to_owned(),
                event: Some(Any {
                    type_url: MARKER_TYPE.to_owned(),
                    value: Vec::new(),
                }),
            })
            .await?;
        Ok(())
    }

    /// Passes events to the reader, the first among them, until the stream
    /// ends or the reader falls behind, and returns the reason. Markers are
    /// not passed on.
    async fn pass_on(
        &self,
        mut events: Streaming<Envelope>,
        first: Envelope,
    ) -> Result<Status, ReaderGone> {
        self.tell(Followed::Live).await?;
        let mut event = first;
        loop {
            if event.topic != MARKER_TOPIC {
                match self.followed.try_send(Followed::Event(event)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => return Ok(behind()),
                    Err(TrySendError::Closed(_)) => return Err(ReaderGone),
                }
            }
            event = match events.message().await {
                Ok(Some(event)) => event,
                Ok(None) => return Ok(ended()),
                Err(reason) => return Ok(reason),
            };
        }
    }

    async fn tell(&self, followed: Followed) -> Result<(), ReaderGone> {
        self.followed.send(followed).await.map_err(|_| ReaderGone)
    }
}

async fn next(events: &mut Option<Streaming<Envelope>>) -> Result<Envelope, Status> {
    match events {
        Some(events) => events.message().await?.ok_or_else(ended),
        None => Err(ended()),
    }
}

/// The status of a stream of events that ended with no error.
fn ended() -> Status {
    Status::unavailable("containerd ended the stream of events")
}

/// The status of a subscription given up for a reader that fell behind.
fn behind() -> Status {
    Status::resource_exhausted(format!("the reader fell {HELD} events behind"))
}
