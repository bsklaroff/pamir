//! The mechanics of a `Sync` stream, which every internal API of Pamir has in
//! one shape. Each end sends everything it holds, then `Complete`, and then
//! each change, and pamird opens another stream where one ends. An end keeps
//! what is its own: the items it queues, the message each becomes, and what it
//! does with a list. Nothing here names a schema.

use std::{
    collections::HashMap,
    fmt::{self, Display, Formatter},
    future::{Future, pending},
    hash::Hash,
    ops::{ControlFlow, Deref},
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use pamir_service_lifecycle::Backoff;
use tokio::{
    select,
    sync::{Notify, mpsc},
    task::coop::consume_budget,
    time::{Instant, sleep},
};
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};
use tonic::Status;
use tracing::warn;

use crate::{
    Connection,
    outbox::{Item, Outbox},
};

/// How many messages an end hands a stream before a reader that falls behind
/// takes them. The rest waits in the outbox, where later changes are merged.
pub const STREAM_BUFFER: usize = 16;

/// The most items queued on a stream beyond its list. Removals are never
/// merged, so a far end that takes nothing would otherwise have an end queue
/// without end.
pub const MOST_CHANGES: usize = 10_000;

/// The first wait before another stream, after one ends.
const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait before another stream. A stream that lasted longer than
/// this was well, and the waits start again from the first.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Sends what `outbox` holds on `stream`, each item as the messages that
/// `messages` makes of it when its turn comes, until the outbox is closed and
/// empty or the far end of the stream is gone. It fails with the outbox's
/// failure, for an end that can send one.
pub async fn deliver<I, M, B>(
    outbox: &Outbox<I>,
    stream: &mpsc::Sender<M>,
    mut messages: impl FnMut(I) -> B,
) -> Result<(), Status>
where
    I: Item,
    B: IntoIterator<Item = M>,
{
    while let Some(next) = outbox.next().await {
        for message in messages(next?) {
            // A far end that is gone needs no more.
            if stream.send(message).await.is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The reason a full list was not read whole.
#[derive(Debug)]
pub enum ListError {
    /// The stream failed.
    Call(Status),
    /// The stream ended before the list's `Complete`.
    Cut,
}

impl Display for ListError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ListError::Call(status) => Display::fmt(status, formatter),
            ListError::Cut => formatter.write_str("the list was cut short"),
        }
    }
}

/// Reads the list that a stream opens with. `take` is given each message, and
/// breaks at the one that says the list is complete. An error means that the
/// list is not whole, and nothing `take` gathered is to be acted on.
///
/// Other tasks get a turn among the messages, as they do in [`changes`].
pub async fn full_list<M>(
    stream: &mut (impl Stream<Item = Result<M, Status>> + Unpin),
    mut take: impl FnMut(M) -> ControlFlow<()>,
) -> Result<(), ListError> {
    while let Some(message) = stream.next().await {
        if take(message.map_err(ListError::Call)?).is_break() {
            return Ok(());
        }
        consume_budget().await;
    }
    Err(ListError::Cut)
}

/// Reads what follows a stream's list, and gives `take` each message, until
/// the stream ends.
///
/// Other tasks get a turn at least once in 128 messages. A read that finds a
/// message buffered does not wait, so a far end that sends without end would
/// otherwise keep the loop from every other task, and from its watchdog.
pub async fn changes<M>(
    stream: &mut (impl Stream<Item = Result<M, Status>> + Unpin),
    mut take: impl FnMut(M),
) -> Result<(), Status> {
    while let Some(message) = stream.next().await {
        take(message?);
        consume_budget().await;
    }
    Ok(())
}

/// Keeps a stream open on `connection`, for an end whose far end cannot make
/// another connection: runs one with `run`, and after it ends another, whose
/// full lists say everything again. Between two it waits, one second at first
/// and twice as long each time up to a minute, so that a failure that repeats
/// is not tried every second. Each stream with `peer` that ends is logged.
///
/// The messages that an earlier stream had yet to send stay with the connection
/// where the far end does not take them, so both ends have to be trusted. It
/// ends with an error that `last` says no other stream can mend, or with none
/// once the connection has ended.
pub async fn resync<E, F>(
    connection: &Connection,
    peer: &str,
    mut run: impl FnMut() -> F,
    last: impl Fn(&E) -> bool,
) -> Option<E>
where
    E: Display,
    F: Future<Output = Result<(), E>>,
{
    let mut backoff = Backoff::new(FIRST_WAIT, LONGEST_WAIT);
    loop {
        let opened = Instant::now();
        let ended = run().await;
        let next = backoff.failed_after(opened.elapsed());
        let seconds = next.as_secs();
        match ended {
            Err(error) if last(&error) => return Some(error),
            Ok(()) => warn!("the sync stream with {peer} ended; resyncing in {seconds} s"),
            Err(error) => {
                warn!("the sync stream with {peer} ended: {error}; resyncing in {seconds} s");
            }
        }
        select! {
            () = connection.ended() => return None,
            () = sleep(next) => {}
        }
    }
}

/// The version of each config that a stream was last sent. An end builds an
/// item's message from its latest records, so a thing queued early may be built
/// from records newer than a config still queued behind it. The configs that
/// the thing needs go ahead of it where they are news to the stream.
pub struct Told<I, V>(HashMap<I, V>);

impl<I: Eq + Hash, V: PartialEq> Told<I, V> {
    pub fn new() -> Self {
        Self(HashMap::new())
    }

    /// Forgets a config that is gone, so that none is held for longer than its
    /// config, and one made again is news.
    pub fn forget(&mut self, config: &I) {
        self.0.remove(config);
    }

    /// The statements that `item` sends: the one that `statement` makes of it,
    /// and ahead of it that of each config in `needs` whose version is not the
    /// one the stream was last sent. It is none where `statement` makes none of
    /// the item itself. `version` gives the version of an item that is a
    /// config.
    pub fn statements<S>(
        &mut self,
        item: I,
        needs: impl IntoIterator<Item = I>,
        version: impl Fn(&I) -> Option<V>,
        statement: impl Fn(&I) -> Option<S>,
    ) -> Vec<S> {
        let Some(last) = statement(&item) else {
            return Vec::new();
        };
        let mut statements = Vec::new();
        for config in needs {
            if let Some(version) = version(&config)
                && self.0.get(&config) != Some(&version)
            {
                statements.extend(statement(&config));
                self.0.insert(config, version);
            }
        }
        if let Some(version) = version(&item) {
            self.0.insert(item, version);
        }
        statements.push(last);
        statements
    }
}

impl<I: Eq + Hash, V: PartialEq> Default for Told<I, V> {
    fn default() -> Self {
        Self::new()
    }
}

/// The place where an end queues what it has to say, on the stream it has
/// open. While it has none, what is queued is dropped, since the next stream's
/// full list says everything.
pub struct Sending<I>(Mutex<Option<Arc<Place<I>>>>);

/// The queue of an open stream.
struct Place<I> {
    outbox: Outbox<I>,
    /// The most items the outbox may hold.
    most: usize,
    /// Told once the outbox holds more.
    behind: Notify,
}

/// The far end of a stream left more than [`MOST_CHANGES`] items unread.
#[derive(Debug)]
pub struct Behind;

impl Display for Behind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the far end left more than {MOST_CHANGES} changes unread"
        )
    }
}

impl<I: Item> Sending<I> {
    pub fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// Queues an item on the open stream, if one is open. A stream whose far
    /// end is too far behind to take it is open no more, and [`Open::keep`]
    /// ends it.
    pub fn push(&self, item: I) {
        let mut open = self.lock();
        if let Some(place) = open.as_ref() {
            place.outbox.push(item);
            if place.outbox.len() > place.most {
                place.behind.notify_one();
                *open = None;
            }
        }
    }

    /// Opens a stream's outbox, with the items of `list` at its head. Nothing
    /// awaits between a snapshot that `list` is worked out from and this, so
    /// every change after the snapshot is queued behind the list. It takes the
    /// place of the outbox before it.
    pub fn open(&self, list: impl IntoIterator<Item = I>) -> Open<'_, I> {
        let outbox = Outbox::new();
        for item in list {
            outbox.push(item);
        }
        let place = Arc::new(Place {
            most: outbox.len() + MOST_CHANGES,
            outbox,
            behind: Notify::new(),
        });
        *self.lock() = Some(Arc::clone(&place));
        Open {
            sending: self,
            place,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<Place<I>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<I: Item> Default for Sending<I> {
    fn default() -> Self {
        Self::new()
    }
}

/// The outbox of an open stream. Dropping it closes the place it was queued
/// from, unless a later stream has taken that.
pub struct Open<'sending, I> {
    sending: &'sending Sending<I>,
    place: Arc<Place<I>>,
}

impl<I: Item> Open<'_, I> {
    /// Runs the stream: sends what is queued on `stream`, each item as the
    /// messages that `messages` makes of it when its turn comes, for as long as
    /// `reading` reads what the far end says. It ends as `reading` does, and
    /// with [`Behind`] once the far end has left too much unread. A far end
    /// that is gone ends `reading` too.
    pub async fn keep<M, B, E>(
        &self,
        stream: &mpsc::Sender<M>,
        messages: impl FnMut(I) -> B,
        reading: impl Future<Output = Result<(), E>>,
    ) -> Result<(), E>
    where
        B: IntoIterator<Item = M>,
        E: From<Behind>,
    {
        let mut reading = pin!(reading);
        select! {
            ended = &mut reading => ended,
            () = self.place.behind.notified() => Err(Behind.into()),
            () = async {
                let _ = deliver(&self.place.outbox, stream, messages).await;
                pending().await
            } => Ok(()),
        }
    }
}

impl<I> Deref for Open<'_, I> {
    type Target = Outbox<I>;

    fn deref(&self) -> &Outbox<I> {
        &self.place.outbox
    }
}

impl<I> Drop for Open<'_, I> {
    fn drop(&mut self) {
        let mut open = self
            .sending
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if open
            .as_ref()
            .is_some_and(|place| Arc::ptr_eq(place, &self.place))
        {
            *open = None;
        }
    }
}

/// A stream handed over to the loop of the service it was opened on.
pub struct Handed<S, M> {
    /// The messages that the far end sends.
    pub incoming: S,
    /// Where the service sends what it has to say. The stream ends once this
    /// is dropped.
    pub outgoing: mpsc::Sender<Result<M, Status>>,
}

/// The end of a hand-over that the handler of a service's `Sync` holds. tonic
/// shares a handler between threads, and a service keeps its state on one, so
/// the handler hands each stream over to the service's loop and answers at
/// once.
pub struct Handoff<S, M>(mpsc::UnboundedSender<Handed<S, M>>);

impl<S, M> Handoff<S, M> {
    /// The handler's end, and the loop's, which takes each stream as it is
    /// opened. A stream opened later takes the place of the one before it.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Handed<S, M>>) {
        let (streams, handed) = mpsc::unbounded_channel();
        (Self(streams), handed)
    }

    /// Hands a stream over, and gives the stream that answers it. It fails
    /// where the service's loop takes no more.
    pub fn hand(&self, incoming: S) -> Result<ReceiverStream<Result<M, Status>>, Status> {
        let (outgoing, answers) = mpsc::channel(STREAM_BUFFER);
        self.0
            .send(Handed { incoming, outgoing })
            .map_err(|_| Status::unavailable("the service is ending"))?;
        Ok(ReceiverStream::new(answers))
    }
}
