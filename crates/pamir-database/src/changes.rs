//! [`Changes`], a role's changes handed to its store and acted on in order,
//! with what a role does beside it: it follows the answers of the changes that
//! a stream brought, and sweeps the records whose time is up.

use std::{
    fmt::Display,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use pamir_service_lifecycle::Clock;
use tokio::{
    select, spawn,
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender, unbounded_channel},
        oneshot,
    },
    time::sleep,
};
use tracing::{debug, warn};

use crate::{ChangeFuture, Database, NotStored, Outcome, Records};

/// How many changes of one stream wait for their answers in a queue, behind the
/// one looked at. A reader that has filled it reads no more, so what its peer
/// has yet to send waits with the peer, which merges it. It counts the changes
/// in the commit being written, and leaves room for more to gather meanwhile.
const UNANSWERED: usize = 64;

/// How long a sweep waits to try again after a full disk refused its change,
/// unless the records change first.
const FULL_RETRY: Duration = Duration::from_secs(60);

/// What a change of `R` came to, once it is acted on.
type Settled<R> = Outcome<<R as Records>::Stored, <R as Records>::Refusal>;

/// A role that acts on each change its store takes.
pub trait Role: Clone + Send + Sync + 'static {
    type Records: Records;

    /// Acts on what a stored change says.
    fn act(&self, stored: &<Self::Records as Records>::Stored);
}

/// The changes of a role. One task acts on every change, in the order it was
/// handed, which is the order the store takes them.
pub struct Changes<A: Role> {
    database: Database<A::Records>,
    handed: UnboundedSender<Handed<A>>,
}

/// A change handed to the store, not yet acted on.
struct Handed<A: Role> {
    /// The role that acts on the outcome.
    role: A,
    outcome: ChangeFuture<<A::Records as Records>::Stored, <A::Records as Records>::Refusal>,
    /// Told the outcome once it is acted on.
    settled: oneshot::Sender<Settled<A::Records>>,
}

/// The future of a change's outcome, which resolves once the outcome is acted
/// on. The change is stored and acted on also where the future is dropped.
pub struct Answer<R: Records>(oneshot::Receiver<Settled<R>>);

impl<R: Records> Future for Answer<R> {
    type Output = Settled<R>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        // The task that settles a change ends only with the runtime.
        Pin::new(&mut self.0)
            .poll(context)
            .map(|settled| settled.unwrap_or(Outcome::NotStored(NotStored::Stopping)))
    }
}

impl<A: Role> Changes<A> {
    /// The changes to an open store. It spawns the task that acts on each,
    /// until the role is gone.
    pub fn new(database: Database<A::Records>) -> Changes<A> {
        let (handed, changes) = unbounded_channel();
        spawn(settle(changes));
        Changes { database, handed }
    }

    /// The store.
    pub fn database(&self) -> &Database<A::Records> {
        &self.database
    }

    /// Hands the store a change that `role` acts on. Nothing awaits between the
    /// handing and the queueing, so the changes are acted on in the order the
    /// store takes them.
    pub fn hand(&self, role: &A, change: <A::Records as Records>::Change) -> Answer<A::Records> {
        let (settled, answered) = oneshot::channel();
        // The task that takes the queue ends only with the runtime.
        let _ = self.handed.send(Handed {
            role: role.clone(),
            outcome: self.database.change(change),
            settled,
        });
        Answer(answered)
    }

    /// Hands the store each change that `next` gives, once its time is up by
    /// `clock`, until the store ends. `next` gives the change that is due first,
    /// from the store's latest records, and is asked again only once they
    /// change. A change stored, or one that lost a race to another, is followed
    /// at once by records that hold it, and one refused for no change waits for
    /// the next.
    pub async fn sweep(
        &self,
        role: &A,
        clock: Clock,
        next: impl Fn(
            &<A::Records as Records>::State,
        ) -> Option<(<A::Records as Records>::Change, SystemTime)>,
    ) where
        <A::Records as Records>::Refusal: Display,
    {
        let mut records = self.database.watch();
        loop {
            let due = next(records.borrow_and_update().state());
            if let Some((change, time)) = due {
                select! {
                    () = sleep(clock.until(time)) => {}
                    changed = records.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        continue;
                    }
                }
                match self.hand(role, change).await {
                    Outcome::Stored(_) => {}
                    Outcome::Refused(refusal) => debug!("a sweep's change was refused: {refusal}"),
                    // The store goes on after a full disk, so the sweep tries
                    // again after a while, or once the records change.
                    Outcome::NotStored(NotStored::Full) => select! {
                        () = sleep(FULL_RETRY) => continue,
                        changed = records.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            continue;
                        }
                    },
                    Outcome::NotStored(NotStored::Stopping | NotStored::Fault) => return,
                }
            }
            // The sweep decides again only from records newer than the ones it
            // just decided from.
            if records.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Acts on each change handed to the store, in the order it was handed, until
/// the role is gone.
async fn settle<A: Role>(mut handed: UnboundedReceiver<Handed<A>>) {
    while let Some(change) = handed.recv().await {
        let outcome = change.outcome.await;
        if let Outcome::Stored(stored) = &outcome {
            change.role.act(stored);
        }
        // A caller that went away needs no outcome.
        let _ = change.settled.send(outcome);
    }
}

/// The answers of the changes that a stream's reader hands to a store. The
/// reader sends each change's answer, and waits while too many are due.
/// [`follow`] takes them.
pub fn answers<R: Records>() -> (mpsc::Sender<Answer<R>>, mpsc::Receiver<Answer<R>>) {
    mpsc::channel(UNANSWERED)
}

/// Waits for each change that a stream's reader handed, in order, until the
/// reader ends. At the first change that is not stored it takes no more, waits
/// for those already in the queue, and ends with that failure.
pub async fn follow<R: Records>(mut answers: mpsc::Receiver<Answer<R>>) -> Result<(), NotStored>
where
    R::Refusal: Display,
{
    let mut failed = None;
    while let Some(answer) = answers.recv().await {
        match answer.await {
            Outcome::Stored(_) => {}
            Outcome::Refused(refusal) => {
                warn!("a change that a stream brought is refused: {refusal}")
            }
            Outcome::NotStored(not_stored) => {
                answers.close();
                failed.get_or_insert(not_stored);
            }
        }
    }
    failed.map_or(Ok(()), Err)
}
