//! A disk for a test, filling, failing, or holding its calls when the test
//! says.

use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::MetadataExt,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread::park,
};

/// A disk for a test, filling, failing, or holding its calls when the test
/// says. It is set on a database's [`Settings`](crate::Settings), and holds
/// every store file the database's thread writes, the one a rewrite makes
/// among them. No program Pamir ships may turn the feature on
/// (`deny-shipped.toml`).
///
/// A full disk refuses a write past the furthest byte written into its file,
/// as a filesystem with no free blocks refuses a write into a hole, and takes
/// one into blocks the file already holds.
#[derive(Clone, Debug, Default)]
pub struct TestDisk(Arc<State>);

#[derive(Debug, Default)]
struct State {
    full: AtomicBool,
    syncs_fail: AtomicBool,
    next_shrink_fails: AtomicBool,
    /// How many syncs the disk has taken.
    syncs: AtomicU64,
    /// The sender a held sync tells the test through, while new files are
    /// held.
    hold: Mutex<Option<Sender<()>>>,
    stall: Mutex<Stall>,
    /// Told when a stall ends.
    stall_ended: Condvar,
    /// Each file the disk has met, by its device and inode.
    files: Mutex<HashMap<(u64, u64), Met>>,
}

/// A disk that takes a long time over its syncs.
#[derive(Debug, Default)]
struct Stall {
    stalled: bool,
    /// Whether a sync waits for the stall to end.
    waited_for: bool,
}

/// A file the disk has met.
#[derive(Debug)]
struct Met {
    /// The furthest byte written into it.
    furthest: u64,
    /// It was empty when the disk first met it, as the file of a store being
    /// written is, and the disk met it since new files were last held.
    new: bool,
}

impl TestDisk {
    /// Fills the disk, from now until [`TestDisk::make_room`].
    pub fn fill(&self) {
        self.0.full.store(true, Ordering::SeqCst);
    }

    /// Gives the disk room again.
    pub fn make_room(&self) {
        self.0.full.store(false, Ordering::SeqCst);
    }

    /// From now, every sync fails, as the syncs of a failing disk do.
    pub fn fail_syncs(&self) {
        self.0.syncs_fail.store(true, Ordering::SeqCst);
    }

    /// Fails the next call that makes a file shorter, as a full disk does on
    /// a filesystem that needs room to change a file's size. redb shrinks its
    /// file after a commit's last sync, so that commit is on disk though the
    /// call failed.
    pub fn fail_next_shrink(&self) {
        self.0.next_shrink_fails.store(true, Ordering::SeqCst);
    }

    /// The first sync of each file the disk meets empty from now on, such as
    /// the one the next rewrite writes, never returns, as the syncs of a hung
    /// disk do. The receiver hears once a sync is held, so that a test can end
    /// the process there.
    pub fn hold_new_files(&self) -> Receiver<()> {
        let (held, receiver) = channel();
        for met in self
            .0
            .files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values_mut()
        {
            met.new = false;
        }
        *self.0.hold.lock().unwrap_or_else(PoisonError::into_inner) = Some(held);
        receiver
    }

    /// From now, every sync waits until [`TestDisk::go_on`], as the syncs of a
    /// disk busy with other writes do.
    pub fn stall(&self) {
        self.stall_state().stalled = true;
    }

    /// Whether a sync waits for the stall to end, so that a test can tell when
    /// a change has reached the disk.
    pub fn stalls_a_sync(&self) -> bool {
        self.stall_state().waited_for
    }

    /// Ends a stall.
    pub fn go_on(&self) {
        *self.stall_state() = Stall::default();
        self.0.stall_ended.notify_all();
    }

    pub(crate) fn wait_out_stall(&self) {
        let mut stall = self.stall_state();
        while stall.stalled {
            stall.waited_for = true;
            stall = self
                .0
                .stall_ended
                .wait(stall)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn stall_state(&self) -> MutexGuard<'_, Stall> {
        self.0.stall.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many syncs the disk has taken, from every file on it.
    pub fn syncs(&self) -> u64 {
        self.0.syncs.load(Ordering::SeqCst)
    }

    pub(crate) fn count_sync(&self) {
        self.0.syncs.fetch_add(1, Ordering::SeqCst);
    }

    /// Takes in a file opened for a store, and gives its device and inode,
    /// the disk's name for it. A file already there holds its
    /// blocks, up to its length, the first time the disk meets it.
    pub(crate) fn know(&self, file: &File) -> (u64, u64) {
        let Ok(metadata) = file.metadata() else {
            return (0, 0);
        };
        let identity = (metadata.dev(), metadata.ino());
        let mut files = self.0.files.lock().unwrap_or_else(PoisonError::into_inner);
        // An empty file is a new one, though the kernel may give it the inode
        // of a file removed before it.
        if metadata.len() == 0 {
            files.insert(
                identity,
                Met {
                    furthest: 0,
                    new: true,
                },
            );
        } else {
            files.entry(identity).or_insert(Met {
                furthest: metadata.len(),
                new: false,
            });
        }
        identity
    }

    /// Whether the disk refuses a write that ends at `end` into the file it
    /// knows as `file`.
    pub(crate) fn refuses(&self, file: (u64, u64), end: u64) -> bool {
        let mut files = self.0.files.lock().unwrap_or_else(PoisonError::into_inner);
        let met = files.entry(file).or_insert(Met {
            furthest: 0,
            new: true,
        });
        if end <= met.furthest {
            return false;
        }
        if self.0.full.load(Ordering::SeqCst) {
            return true;
        }
        met.furthest = end;
        false
    }

    pub(crate) fn syncs_fail(&self) -> bool {
        self.0.syncs_fail.load(Ordering::SeqCst)
    }

    /// Whether this shrink fails. A failure the test asked for is taken by it.
    pub(crate) fn shrink_fails(&self) -> bool {
        self.0.next_shrink_fails.swap(false, Ordering::SeqCst)
    }

    /// Holds the calling thread for good where new files are held and `file`
    /// is one, once the test has heard.
    pub(crate) fn hold(&self, file: (u64, u64)) {
        let new = self
            .0
            .files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&file)
            .is_some_and(|met| met.new);
        let held = self
            .0
            .hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(held) = held
            && new
        {
            let _ = held.send(());
            loop {
                park();
            }
        }
    }
}
