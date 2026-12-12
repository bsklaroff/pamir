//! One role's records, kept in a state in memory, owned by a job
//! thread of its own, made durable in a redb store. The thread decides
//! every change against the state, one after another, stores what it wrote,
//! and then publishes an immutable snapshot of the state for the loop to read,
//! so that no commit waits on the disk on the event loop. Changes that wait
//! together share one commit and its syncs. See
//! `docs/reference/internals/database.md`.
//!
//! The crate holds no record. Each role gives it its own as [`Records`].

mod database;
mod disk;
mod file;
mod records;
mod store;
#[cfg(feature = "test-disk")]
mod test_disk;
mod thread;

pub use database::{Answer, Database, DatabaseFailed, NotStored, Outcome, Settings, Snapshot};
pub use file::{OpenError, Opened};
pub use records::{BoxError, Decision, Migration, MigrationWork, Record, Records, Write};
pub use store::{StoredRecord, Tables};
#[cfg(feature = "test-disk")]
pub use test_disk::TestDisk;
