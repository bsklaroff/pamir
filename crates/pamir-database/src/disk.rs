//! The storage under redb: the store's file, through redb's own
//! [`FileBackend`], with a note of what failed: a full disk, unless a call
//! failed otherwise, which outranks it. redb's error does not say whether a
//! write or a sync failed, and the thread answers the two apart: a write that
//! found the disk full leaves the commit on disk only where it came after the
//! commit's last sync, as when redb shrinks the file, which the store opened
//! again says, and a sync that failed leaves the file unknown.

use std::{
    fmt::Display,
    fs::File,
    io::ErrorKind,
    ops::Bound,
    sync::{Arc, Mutex, PoisonError},
};

use redb::{BackendError, StorageBackend, backends::FileBackend};
#[cfg(feature = "test-disk")]
use rustix::io::Errno;

use crate::Settings;
#[cfg(feature = "test-disk")]
use crate::TestDisk;

/// The kind of failure a store's storage met when a call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Met {
    /// A write found the disk full, or the owner's quota used up.
    Full,
    /// Anything else: a read, a sync, or a write that failed otherwise.
    Fault,
}

/// How a write to the store failed, by what the thread does next.
#[derive(Debug)]
pub(crate) enum Failure {
    /// A write found the disk full. Its commit is on disk only where the write
    /// came after the commit's last sync, which the store opened again says.
    Full,
    /// Anything else, after which what the file holds is known only by
    /// reading it again.
    Fault(String),
}

/// The failure a store's storage noted since a write transaction began: a
/// fault, where any call failed otherwise, or else a full disk. redb goes on
/// after a write it makes without regard for the outcome, so a full disk noted
/// there gives way to a sync that fails later in the same transaction. The
/// thread reads it after an error.
#[derive(Clone, Debug, Default)]
pub(crate) struct Noted(Arc<Mutex<Option<Met>>>);

impl Noted {
    /// Forgets what was noted, before a write transaction begins.
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }

    /// Sorts an error by what the storage noted, and forgets it.
    pub(crate) fn failure(&self, error: impl Display) -> Failure {
        match self.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            Some(Met::Full) => Failure::Full,
            Some(Met::Fault) | None => Failure::Fault(error.to_string()),
        }
    }

    fn note<T>(&self, result: Result<T, BackendError>, met: Met) -> Result<T, BackendError> {
        if result.is_err() {
            let mut noted = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if noted.is_none() || met == Met::Fault {
                *noted = Some(met);
            }
        }
        result
    }

    /// Notes a failed write as a full disk where the kernel said so.
    fn note_write(&self, result: Result<(), BackendError>) -> Result<(), BackendError> {
        let met = match &result {
            Err(BackendError::Io(error)) if full(error.kind()) => Met::Full,
            _ => Met::Fault,
        };
        self.note(result, met)
    }
}

/// Whether an error says the disk is full, or the owner's quota used up.
pub(crate) fn full(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::StorageFull | ErrorKind::QuotaExceeded)
}

/// A store's storage.
#[derive(Debug)]
pub(crate) struct Disk {
    file: FileBackend,
    noted: Noted,
    /// The test's disk, and the file's device and inode.
    #[cfg(feature = "test-disk")]
    test: (TestDisk, (u64, u64)),
}

impl Disk {
    pub(crate) fn new(file: File, noted: Noted, settings: &Settings) -> Disk {
        #[cfg(not(feature = "test-disk"))]
        let _ = settings;
        Disk {
            #[cfg(feature = "test-disk")]
            test: (settings.disk.clone(), settings.disk.know(&file)),
            file: FileBackend::new(file),
            noted,
        }
    }
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        self.noted.note(self.file.len(), Met::Fault)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.noted.note(self.file.read(offset, out), Met::Fault)
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        #[cfg(feature = "test-disk")]
        if self.file.len().is_ok_and(|now| len < now) && self.test.0.shrink_fails() {
            return self
                .noted
                .note_write(Err(BackendError::Io(ErrorKind::StorageFull.into())));
        }
        self.noted.note_write(self.file.set_len(len))
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        #[cfg(feature = "test-disk")]
        {
            self.test.0.hold(self.test.1);
            self.test.0.wait_out_stall();
            self.test.0.count_sync();
        }
        #[cfg(feature = "test-disk")]
        if self.test.0.syncs_fail() {
            return self
                .noted
                .note(Err(BackendError::Io(Errno::IO.into())), Met::Fault);
        }
        self.noted.note(self.file.sync_data(), Met::Fault)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        #[cfg(feature = "test-disk")]
        if let Ok(length) = u64::try_from(data.len())
            && self
                .test
                .0
                .refuses(self.test.1, offset.saturating_add(length))
        {
            return self
                .noted
                .note_write(Err(BackendError::Io(ErrorKind::StorageFull.into())));
        }
        self.noted.note_write(self.file.write(offset, data))
    }

    fn close(&self) -> Result<(), BackendError> {
        self.file.close()
    }

    fn try_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.file.try_lock_range(start, end)
    }

    fn try_lock_shared_range(
        &self,
        start: Bound<u64>,
        end: Bound<u64>,
    ) -> Result<bool, BackendError> {
        self.file.try_lock_shared_range(start, end)
    }

    fn lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.lock_range(start, end)
    }

    fn lock_shared_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.lock_shared_range(start, end)
    }

    fn unlock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<(), BackendError> {
        self.file.unlock_range(start, end)
    }

    fn query_lock_range(&self, start: Bound<u64>, end: Bound<u64>) -> Result<bool, BackendError> {
        self.file.query_lock_range(start, end)
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use insta::assert_snapshot;
    use redb::BackendError;

    use super::{Met, Noted};

    /// A full disk noted, and then a sync that failed in the same
    /// transaction, is a fault, since redb goes on after a write it makes
    /// without regard for the outcome. A full disk alone is a full disk, and a
    /// fault noted first stays one.
    #[test]
    fn a_fault_outranks_a_full_disk() {
        let full = || Err::<(), _>(BackendError::Io(ErrorKind::StorageFull.into()));
        let failed = || Err::<(), _>(BackendError::Io(ErrorKind::Other.into()));
        let full_then_failed = Noted::default();
        let _ = full_then_failed.note_write(full());
        let _ = full_then_failed.note(failed(), Met::Fault);
        let only_full = Noted::default();
        let _ = only_full.note_write(full());
        let failed_then_full = Noted::default();
        let _ = failed_then_full.note(failed(), Met::Fault);
        let _ = failed_then_full.note_write(full());
        assert_snapshot!(
            format!(
                "full, then a failed sync: {:?}\nfull alone: {:?}\na failed sync, then full: {:?}",
                full_then_failed.failure("the sync failed"),
                only_full.failure("no room"),
                failed_then_full.failure("the sync failed"),
            ),
            @r#"
        full, then a failed sync: Fault("the sync failed")
        full alone: Full
        a failed sync, then full: Fault("the sync failed")
        "#
        );
    }
}
