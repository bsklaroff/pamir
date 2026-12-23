//! The database's thread, the single writer. It opens the store, then takes
//! each change the loop hands it. A change begins a commit, and every change
//! waiting once it is decided joins it, up to the largest commit. The thread
//! decides each change against a copy of the state, in order, stores what
//! they wrote in one write transaction, publishes the copy, and only then
//! answers.

use std::{cmp::min, sync::Arc, time::Duration};

use pamir_service_lifecycle::Jobs;
use tokio::sync::{oneshot, watch};
use tracing::{error, info, warn};

use crate::{
    NotStored, OpenError, Opened, Outcome, Record, Records, Settings, Snapshot, Write,
    disk::Failure,
    file::{self, Cause, First, Place},
    store::{Meta, Sizes, Store},
};

/// The first wait before a rewrite that met a full disk is tried again. The
/// wait doubles with each failure.
const FIRST_RETRY: Duration = Duration::from_secs(60);

/// The longest wait before a rewrite that met a full disk is tried again.
const LAST_RETRY: Duration = Duration::from_secs(60 * 60);

/// A job the loop hands the thread.
pub(crate) enum Job<R: Records> {
    Change {
        change: R::Change,
        answer: ChangeAnswer<R>,
    },
    /// The loop's deadline for a rewrite has passed.
    Rewrite,
}

/// A change's outcome.
type ChangeOutcome<R> = Outcome<<R as Records>::Stored, <R as Records>::Refusal>;

/// Where a change's outcome goes.
pub(crate) type ChangeAnswer<R> = oneshot::Sender<ChangeOutcome<R>>;

/// The rewrite the store owes. A task on the loop turns it into a deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owed {
    /// No value removed or replaced since the last rewrite is in the file.
    Nothing,
    /// Values removed or replaced since the last rewrite are in the file, and
    /// are rewritten away within a day.
    Removed,
    /// This many rewrites in a row met a full disk, and the next is tried
    /// after [`retry_after`].
    Failed(u32),
}

/// The wait before a rewrite that has met a full disk `attempts` times in a
/// row is tried again: a minute, doubled with each failure, up to an hour.
pub(crate) fn retry_after(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(16);
    min(FIRST_RETRY.saturating_mul(1 << doublings), LAST_RETRY)
}

/// The channels by which the thread tells the loop how it stands.
pub(crate) struct Channels<R: Records> {
    pub(crate) opened: oneshot::Sender<Result<Opened, OpenError>>,
    /// The fault that ended the thread, once one has.
    pub(crate) fault: watch::Sender<Option<Arc<str>>>,
    pub(crate) snapshots: watch::Sender<Snapshot<R::State>>,
    /// How many changes the thread has answered.
    pub(crate) answered: watch::Sender<u64>,
    pub(crate) owed: watch::Sender<Owed>,
}

/// The thread's body.
pub(crate) fn serve<R: Records>(settings: Settings, mut jobs: Jobs<Job<R>>, channels: Channels<R>) {
    let Channels {
        opened,
        fault,
        snapshots,
        answered,
        owed,
    } = channels;
    let First {
        place,
        mut store,
        state,
        commit,
        live,
        opened: versions,
        rewritten,
    } = match file::open::<R>(&settings) {
        Ok(first) => first,
        Err(error) => {
            let _ = opened.send(Err(error));
            return;
        }
    };
    snapshots.send_replace(Snapshot {
        state: Arc::new(state),
        commit,
    });
    let mut serving = Serving::<R> {
        settings,
        place,
        fault,
        snapshots,
        answered,
        owed,
        tally: Tally { live, removed: 0 },
        full: false,
    };
    if !rewritten {
        serving.rewrite_met_a_full_disk();
    }
    let _ = opened.send(Ok(versions));
    while let Some(job) = jobs.next() {
        let mut batch = Batch::<R>::new(&serving.snapshots.borrow());
        batch.take(job);
        while batch.decided.len() < serving.settings.largest_commit
            && let Some(job) = jobs.waiting()
        {
            batch.take(job);
        }
        let asked = batch.asked;
        store = match serving.commit(store, batch) {
            Ok(store) => store,
            Err(Fault) => return,
        };
        if serving.rewrite_due(asked) {
            store = match serving.rewrite(store) {
                Ok(store) => store,
                Err(Fault) => return,
            };
        }
    }
    if let Err(error) = store.close() {
        warn!(
            "`{}` did not close cleanly: {error}",
            serving.place.path.display()
        );
    }
}

/// One commit's changes, each decided as the thread takes it, against a copy
/// of the published state that holds the changes decided before it. A change
/// handed while one is decided joins the commit.
struct Batch<R: Records> {
    state: R::State,
    /// The commit's number.
    number: u64,
    /// The records the stored changes write, in order.
    writes: Vec<Write<R::Record>>,
    /// Each change's answer, and its outcome once the commit is stored.
    decided: Vec<(ChangeAnswer<R>, ChangeOutcome<R>)>,
    /// The loop asked for a rewrite.
    asked: bool,
}

impl<R: Records> Batch<R> {
    /// A commit after `published`. It copies the published state, and the
    /// copy costs a pointer.
    fn new(published: &Snapshot<R::State>) -> Batch<R> {
        Batch {
            state: R::State::clone(&published.state),
            number: published.commit + 1,
            writes: Vec::new(),
            decided: Vec::new(),
            asked: false,
        }
    }

    fn take(&mut self, job: Job<R>) {
        match job {
            Job::Change { change, answer } => {
                let outcome = match R::decide(&self.state, change) {
                    Ok((stored, writes)) => {
                        for write in &writes {
                            R::apply(&mut self.state, write, self.number);
                        }
                        self.writes.extend(writes);
                        Outcome::Stored(stored)
                    }
                    Err(refusal) => Outcome::Refused(refusal),
                };
                self.decided.push((answer, outcome));
            }
            Job::Rewrite => self.asked = true,
        }
    }
}

/// The thread's state between commits, beside the store.
struct Serving<R: Records> {
    settings: Settings,
    /// The store's directory, locked until the thread ends.
    place: Place,
    fault: watch::Sender<Option<Arc<str>>>,
    snapshots: watch::Sender<Snapshot<R::State>>,
    answered: watch::Sender<u64>,
    owed: watch::Sender<Owed>,
    tally: Tally,
    /// The last commit met a full disk, and the thread logged it.
    full: bool,
}

/// The bytes of the store's records, and of the values removed or replaced
/// since the last rewrite. Those values stay in the file until their pages are
/// used again.
struct Tally {
    live: u64,
    removed: u64,
}

impl Tally {
    fn add(&mut self, sizes: Sizes) {
        self.live = (self.live + sizes.added).saturating_sub(sizes.removed);
        self.removed += sizes.removed;
    }
}

/// A fault, after which the thread takes no more jobs.
struct Fault;

/// How a commit's writes reached the disk.
enum Written {
    /// On disk, with these sizes, and nothing failed.
    Clean(Sizes),
    /// On disk, with these sizes, though the disk was found full after the
    /// commit's last sync.
    AfterFull(Sizes),
    /// Not on disk, since the disk was full.
    Full,
}

impl<R: Records> Serving<R> {
    /// Stores what a batch's changes wrote, publishes its state, and answers
    /// each change in the order it was handed. A full disk leaves the commit on
    /// disk only where it came after the commit's last sync, which the store
    /// opened again says.
    fn commit(&mut self, store: Store, batch: Batch<R>) -> Result<Store, Fault> {
        let Batch {
            state,
            number,
            writes,
            decided,
            asked: _,
        } = batch;
        // A commit of refusals alone stores nothing and takes no number.
        if writes.is_empty() {
            self.answer(decided, None);
            return Ok(store);
        }
        let (store, stored) = match self.store(store, number, &writes) {
            Ok(stored) => stored,
            Err(Fault) => {
                self.answer(decided, Some(NotStored::Fault));
                return Err(Fault);
            }
        };
        let not_stored = match stored {
            Written::Clean(sizes) => {
                self.publish(state, number, sizes);
                if self.full {
                    info!("`{}` has room again", self.place.path.display());
                    self.full = false;
                }
                None
            }
            // A commit that met a full disk after its last sync says nothing
            // of room.
            Written::AfterFull(sizes) => {
                self.publish(state, number, sizes);
                None
            }
            Written::Full => {
                if !self.full {
                    error!(
                        "`{}` has no room: a commit of {} was not stored, and none will be \
                         until there is room",
                        self.place.path.display(),
                        decided.len()
                    );
                    self.full = true;
                }
                Some(NotStored::Full)
            }
        };
        self.answer(decided, not_stored);
        Ok(store)
    }

    /// Publishes a stored commit's state, and counts its bytes.
    fn publish(&mut self, state: R::State, number: u64, sizes: Sizes) {
        self.tally.add(sizes);
        self.snapshots.send_replace(Snapshot {
            state: Arc::new(state),
            commit: number,
        });
        // A rewrite already owed for a full disk keeps its back-off.
        if self.tally.removed > 0 && *self.owed.borrow() == Owed::Nothing {
            self.owe(Owed::Removed);
        }
    }

    /// Stores a commit's writes. redb answers every call after a failed write
    /// with that failure, so after a full disk the thread opens the store
    /// again. A failure past the commit's last sync, such as the shrinking of
    /// the file, leaves the commit on disk, so the store opened again says
    /// whether it holds the commit.
    fn store(
        &mut self,
        store: Store,
        number: u64,
        writes: &[Write<R::Record>],
    ) -> Result<(Store, Written), Fault> {
        let mut sizes = Sizes::default();
        let stored = store.store(number, writes, &mut sizes);
        match stored {
            Ok(()) => Ok((store, Written::Clean(sizes))),
            Err(Failure::Fault(reason)) => Err(self.fail(&reason)),
            Err(Failure::Full) => {
                let store = file::reopen(store, &self.place, &self.settings).map_err(|reason| {
                    self.fail(&format!(
                        "it met a full disk, and did not open again: {reason}"
                    ))
                })?;
                match store.meta() {
                    Ok(Some(meta)) if meta.commit == number => {
                        warn!(
                            "`{}` met a full disk after commit {number} was on disk, so the \
                             commit stands",
                            self.place.path.display()
                        );
                        Ok((store, Written::AfterFull(sizes)))
                    }
                    Ok(Some(_)) => Ok((store, Written::Full)),
                    Ok(None) => Err(self.fail(&self.place.reason(Cause::NotPamirs))),
                    Err(cause) => Err(self.fail(&self.place.reason(cause))),
                }
            }
        }
    }

    /// Answers each change in the order it was handed: as decided, or as not
    /// stored for `not_stored`. The count of answers is raised first, so that
    /// the loop's watch on stalls has seen it by the time an answer resolves.
    fn answer(
        &self,
        decided: Vec<(ChangeAnswer<R>, ChangeOutcome<R>)>,
        not_stored: Option<NotStored>,
    ) {
        let count = u64::try_from(decided.len()).unwrap_or(u64::MAX);
        self.answered.send_modify(|answered| *answered += count);
        for (answer, outcome) in decided {
            let _ = answer.send(match not_stored {
                None => outcome,
                Some(not_stored) => Outcome::NotStored(not_stored),
            });
        }
    }

    /// Whether to rewrite after this commit. Once the bytes removed reach the
    /// bytes live, a rewrite keeps the time spent rewriting in proportion to
    /// the change, and the file within a small multiple of the records in it.
    /// The loop's deadline asks for the rest: a day after a removal, and after
    /// a back-off once a rewrite has met a full disk.
    fn rewrite_due(&self, asked: bool) -> bool {
        match *self.owed.borrow() {
            Owed::Nothing => false,
            Owed::Removed => asked || self.tally.removed >= self.tally.live,
            Owed::Failed(_) => asked,
        }
    }

    /// Rewrites the store from its live records, so that what was removed or
    /// replaced is gone from the file. A full disk leaves the store as it was,
    /// to be rewritten after a back-off.
    fn rewrite(&mut self, store: Store) -> Result<Store, Fault> {
        let meta = Meta::newest::<R>(self.snapshots.borrow().commit);
        let kinds = <R::Record as Record>::KINDS;
        match file::rewrite(&self.place, &self.settings, Some(&store), kinds, &meta) {
            Ok(rewritten) => {
                info!(
                    "rewrote `{}`, which now holds {} bytes of records",
                    self.place.path.display(),
                    self.tally.live
                );
                self.tally.removed = 0;
                self.owe(Owed::Nothing);
                // The old store's file has no name now, and the kernel frees it
                // once the store is closed.
                drop(store);
                Ok(rewritten)
            }
            Err(Failure::Full) => {
                self.rewrite_met_a_full_disk();
                Ok(store)
            }
            Err(Failure::Fault(reason)) => Err(self.fail(&reason)),
        }
    }

    /// Owes the rewrite again after a back-off, and says when.
    fn rewrite_met_a_full_disk(&self) {
        let attempts = match *self.owed.borrow() {
            Owed::Failed(attempts) => attempts.saturating_add(1),
            Owed::Nothing | Owed::Removed => 1,
        };
        self.owe(Owed::Failed(attempts));
        warn!(
            "`{}` has no room for its rewrite, so what was removed or replaced stays in the \
             file: trying again in {} min",
            self.place.path.display(),
            retry_after(attempts).as_secs() / 60
        );
    }

    /// Publishes the rewrite the store owes, only when it changes, so that the
    /// loop's deadline is set once.
    fn owe(&self, owed: Owed) {
        self.owed.send_if_modified(|now| {
            let changed = *now != owed;
            *now = owed;
            changed
        });
    }

    /// Tells the loop that the store failed. pamird then ends, and its next
    /// start reads the store afresh.
    fn fail(&self, reason: &str) -> Fault {
        self.fault.send_replace(Some(Arc::from(reason)));
        Fault
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::{self, Write};

    use insta::assert_snapshot;

    use super::retry_after;

    /// The wait before a rewrite is tried again doubles from a minute, and
    /// stops at an hour however many tries have failed.
    #[test]
    fn retries_a_rewrite_after_a_wait_that_doubles_up_to_an_hour() -> Result<(), fmt::Error> {
        let mut seen = String::new();
        for attempts in [1, 2, 3, 6, 7, 8, u32::MAX] {
            writeln!(
                seen,
                "{attempts}: {} min",
                retry_after(attempts).as_secs() / 60
            )?;
        }
        assert_snapshot!(seen, @"
        1: 1 min
        2: 2 min
        3: 4 min
        6: 32 min
        7: 60 min
        8: 60 min
        4294967295: 60 min
        ");
        Ok(())
    }
}
