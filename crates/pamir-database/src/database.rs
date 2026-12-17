//! The loop's end of a database: it hands the thread changes, never waits, and
//! reads the latest snapshot of the state. A change's future is what waits: it
//! resolves only once the outcome is on disk.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    future::{Future, pending},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use pamir_service_lifecycle::{JobThread, Threads};
use tokio::{
    spawn,
    sync::{oneshot, watch},
    time::{Instant, timeout},
};
use tracing::warn;

#[cfg(feature = "test-disk")]
use crate::TestDisk;
use crate::{
    OpenError, Opened, Records,
    file::{Cause, file_name},
    thread::{self, Channels, Job, Owed, retry_after},
};

/// The largest commit unless a caller sets another. It is a round number, not
/// a measurement.
const LARGEST_COMMIT: usize = 256;

/// How long the oldest change waits before the loop logs that the disk is
/// slow.
const STALL: Duration = Duration::from_secs(5);

/// How long a removed or replaced record may stay in the store's file before
/// a rewrite. tokio's clock does not run while the machine is suspended, so it
/// is a day of the machine running.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The directory holding a database's store, and the largest commit its
/// thread makes.
#[derive(Clone, Debug)]
pub struct Settings {
    pub(crate) directory: PathBuf,
    pub(crate) largest_commit: usize,
    #[cfg(feature = "test-disk")]
    pub(crate) disk: TestDisk,
}

impl Settings {
    /// The store in `directory`, a file named for the role, such as
    /// `control.redb`, with commits of at most 256 changes. The thread makes
    /// the directory where it is missing, and locks it.
    pub fn new(directory: impl Into<PathBuf>) -> Settings {
        Settings {
            directory: directory.into(),
            largest_commit: LARGEST_COMMIT,
            #[cfg(feature = "test-disk")]
            disk: TestDisk::default(),
        }
    }

    /// The most changes one commit takes. The rest wait for the next commit,
    /// which begins the moment this one's sync returns.
    pub fn largest_commit(self, changes: NonZeroUsize) -> Settings {
        Settings {
            largest_commit: changes.get(),
            ..self
        }
    }

    /// The store's files on a disk the test fills, or whose syncs it fails.
    #[cfg(feature = "test-disk")]
    pub fn test_disk(self, disk: TestDisk) -> Settings {
        Settings { disk, ..self }
    }
}

/// A change's outcome. A [`ChangeFuture`] gives it only once the disk holds
/// what it says.
#[derive(Debug)]
pub enum Outcome<Stored, Refusal> {
    /// The commit's sync returned, and the whole change is on disk.
    Stored(Stored),
    /// The role refused the change against the state the changes before it
    /// left, and nothing of it is on disk. The changes that shared its commit
    /// stand.
    Refused(Refusal),
    /// The change was not answered as stored. [`NotStored`] says what of it is
    /// on disk.
    NotStored(NotStored),
}

/// The reasons a change was not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotStored {
    /// The disk had no room for the commit holding the change, whichever of
    /// its changes did not fit. Nothing of that commit is on disk, and a
    /// refusal in it was decided against a state that is gone.
    Full,
    /// The thread has ended, as it does when pamird stops. Nothing of the
    /// change is on disk, since the thread never took it.
    Stopping,
    /// The store failed, and pamird is ending. Whether the change is on disk
    /// is unknown: a sync that failed may have written its commit, and
    /// pamird's next start reads what the store holds.
    Fault,
}

/// The state as of one commit, for the loop to hold as long as it needs. It
/// never changes: a later commit publishes a new snapshot.
pub struct Snapshot<State> {
    pub(crate) state: Arc<State>,
    pub(crate) commit: u64,
}

impl<State> Clone for Snapshot<State> {
    fn clone(&self) -> Snapshot<State> {
        Snapshot {
            state: Arc::clone(&self.state),
            commit: self.commit,
        }
    }
}

impl<State> Snapshot<State> {
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The number of the last commit the state holds, 0 for a store that has
    /// stored nothing.
    pub fn commit(&self) -> u64 {
        self.commit
    }
}

/// A store's failure, after which pamird ends and reads the store afresh at
/// its next start.
#[derive(Debug)]
pub struct DatabaseFailed {
    path: Arc<Path>,
    reason: Arc<str>,
}

impl Display for DatabaseFailed {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "`{}` failed, so what it holds is known only by reading it again: {}",
            self.path.display(),
            self.reason
        )
    }
}

impl Error for DatabaseFailed {}

/// The loop's end of a database. It stays on the loop's thread.
pub struct Database<R: Records> {
    path: Arc<Path>,
    thread: JobThread<Job<R>>,
    fault: watch::Receiver<Option<Arc<str>>>,
    snapshots: watch::Receiver<Snapshot<R::State>>,
    handed: watch::Sender<u64>,
}

impl<R: Records> Database<R> {
    /// Starts the database's thread, named `name`, and resolves once the
    /// thread has opened the store, or made it, run the migrations that are
    /// due, read every record, rewritten the store, and published the first
    /// snapshot. It is called on the loop, before the service is ready.
    pub async fn open(
        threads: &impl Threads,
        name: &'static str,
        settings: Settings,
    ) -> Result<(Database<R>, Opened), OpenError> {
        let (opened_sender, opened) = oneshot::channel();
        let (fault_sender, fault) = watch::channel(None);
        let (snapshots_sender, snapshots) = watch::channel(Snapshot {
            state: Arc::new(R::State::default()),
            commit: 0,
        });
        let (answered_sender, answered) = watch::channel(0);
        let (owed_sender, owed) = watch::channel(Owed::Nothing);
        let (handed, handed_receiver) = watch::channel(0);
        let channels = Channels {
            opened: opened_sender,
            fault: fault_sender,
            snapshots: snapshots_sender,
            answered: answered_sender,
            owed: owed_sender,
        };
        let path: Arc<Path> = settings.directory.join(file_name(R::NAME)).into();
        let thread = threads
            .start_thread(name, move |jobs| {
                thread::serve::<R>(settings, jobs, channels);
            })
            .map_err(|error| OpenError::new(&path, Cause::Io(error)))?;
        spawn(watch_stalls(Arc::clone(&path), handed_receiver, answered));
        spawn(rewrite_when_owed(thread.clone(), owed));
        let database = Database {
            path,
            thread,
            fault,
            snapshots,
            handed,
        };
        match opened.await {
            Ok(Ok(opened)) => Ok((database, opened)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(OpenError::new(&database.path, Cause::Ended)),
        }
    }

    /// Hands the thread a change, and never waits. The change is decided and
    /// stored whether or not its future is still held, so whatever acts on the
    /// change holds the future, and not a call that may end first.
    pub fn change(&self, change: R::Change) -> ChangeFuture<R::Stored, R::Refusal> {
        let (answer, receiver) = oneshot::channel();
        // A change the ended thread refuses drops its answer's sender, and the
        // future then reads from the thread's fault why it ended.
        if self.thread.hand(Job::Change { change, answer }).is_ok() {
            self.handed.send_modify(|handed| *handed += 1);
        }
        ChangeFuture {
            receiver,
            fault: self.fault.clone(),
        }
    }

    /// The latest snapshot of the state. Once a change's future has resolved,
    /// the snapshot holds the change.
    pub fn snapshot(&self) -> Snapshot<R::State> {
        self.snapshots.borrow().clone()
    }

    /// Each snapshot of the state, as each commit that stores something
    /// publishes it, before it answers the commit's changes. A receiver
    /// remembers the last snapshot it saw, so its `changed` resolves at once
    /// where a commit came since, however late it is awaited. A new receiver
    /// has seen none, so its first `changed` resolves at once. It ends with the
    /// store.
    pub fn watch(&self) -> watch::Receiver<Snapshot<R::State>> {
        self.snapshots.clone()
    }

    /// Resolves if the store fails, and never otherwise. pamird awaits it
    /// beside its request to stop, and ends with it.
    pub async fn failed(&self) -> DatabaseFailed {
        let mut fault = self.fault.clone();
        let reason = fault
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|fault| fault.clone());
        match reason {
            Some(reason) => DatabaseFailed {
                path: Arc::clone(&self.path),
                reason,
            },
            None => pending().await,
        }
    }
}

/// The future of a change's outcome. It resolves once the thread has answered.
/// If the thread ended first, it says why: pamird is stopping, or the store
/// failed.
pub struct ChangeFuture<Stored, Refusal> {
    receiver: oneshot::Receiver<Outcome<Stored, Refusal>>,
    fault: watch::Receiver<Option<Arc<str>>>,
}

impl<Stored, Refusal> Future for ChangeFuture<Stored, Refusal> {
    type Output = Outcome<Stored, Refusal>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let change = self.get_mut();
        match Pin::new(&mut change.receiver).poll(context) {
            Poll::Ready(Ok(outcome)) => Poll::Ready(outcome),
            Poll::Ready(Err(_)) => Poll::Ready(Outcome::NotStored(match *change.fault.borrow() {
                Some(_) => NotStored::Fault,
                None => NotStored::Stopping,
            })),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Logs once when a change waits and the thread has answered nothing for five
/// seconds, and once more when it answers again. It runs a deadline only while
/// a change waits, and ends with the thread or the database.
async fn watch_stalls(
    path: Arc<Path>,
    mut handed: watch::Receiver<u64>,
    mut answered: watch::Receiver<u64>,
) {
    loop {
        // Only a change handed makes one wait, so the wait is for the count
        // handed to pass the count answered.
        if handed
            .wait_for(|handed| *handed > *answered.borrow())
            .await
            .is_err()
        {
            return;
        }
        let since = Instant::now();
        match timeout(STALL, answered.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return,
            Err(_) => {}
        }
        warn!(
            "`{}` has answered nothing for {} s while a change waits: its disk is slow or has \
             failed",
            path.display(),
            STALL.as_secs()
        );
        if answered.changed().await.is_err() {
            return;
        }
        warn!(
            "`{}` answered again, after {} s without an answer while a change waited",
            path.display(),
            since.elapsed().as_secs()
        );
    }
}

/// Hands the thread a rewrite when the store owes one: a day after a record
/// was removed or replaced, unless a rewrite came first, so that a removed
/// record, such as a spec that held a secret, does not stay in the file, and
/// after a back-off once a rewrite has met a full disk. It runs a deadline only
/// while a rewrite is owed, and ends with the thread.
async fn rewrite_when_owed<R: Records>(thread: JobThread<Job<R>>, mut owed: watch::Receiver<Owed>) {
    loop {
        let wait = match *owed.borrow_and_update() {
            Owed::Nothing => None,
            Owed::Removed => Some(DAY),
            Owed::Failed(attempts) => Some(retry_after(attempts)),
        };
        let changed = match wait {
            None => owed.changed().await,
            Some(wait) => match timeout(wait, owed.changed()).await {
                Ok(changed) => changed,
                Err(_) => {
                    if thread.hand(Job::Rewrite).is_err() {
                        return;
                    }
                    owed.changed().await
                }
            },
        };
        if changed.is_err() {
            return;
        }
    }
}
