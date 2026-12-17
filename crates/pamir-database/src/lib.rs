//! The database of one of pamird's roles. The crate defines [`Records`], the
//! interface a role implements, and stores the role's records in a redb store,
//! with a job thread as its single writer. The thread decides every change
//! against the role's state in memory, one after another, stores what the
//! change writes, and then publishes an immutable snapshot of the state for the
//! loop to read, so that the event loop never waits on the disk. Changes that
//! wait together share one commit and its syncs. See
//! `docs/reference/internals/database.md`.

mod changes;
mod database;
mod disk;
mod file;
mod records;
mod store;
#[cfg(feature = "test-disk")]
mod test_disk;
mod thread;

pub use changes::{Answer, Changes, Role, answers, follow};
pub use database::{
    ChangeFuture, Database, DatabaseFailed, NotStored, Outcome, Settings, Snapshot,
};
pub use file::{OpenError, Opened};
pub use records::{BoxError, Decision, Migration, MigrationFunction, Record, Records, Write};
pub use store::{StoredRecord, Tables};
#[cfg(feature = "test-disk")]
pub use test_disk::TestDisk;
