//! The worker role's records, and its state, `decide`, and `apply`. The
//! role keeps no kind of record yet.

use pamir_database::{BoxError, Decision, Migration, Record, Records, Write};

mod migrations;

/// The worker role's schema, generated from `proto/pamir/records/worker`:
/// `Record`, which names every kind, and each kind's message.
pub mod schema {
    include!(concat!(env!("OUT_DIR"), "/pamir.records.worker.rs"));
}

/// The worker role's records: their schema, and how a change to them is
/// decided.
pub struct Worker;

impl Records for Worker {
    const NAME: &'static str = "worker";
    const MIGRATIONS: &'static [Migration] = migrations::MIGRATIONS;
    type Record = WorkerRecord;
    type State = WorkerState;
    type Change = WorkerChange;
    type Stored = ();
    type Refusal = WorkerRefusal;

    fn decide(_state: &WorkerState, change: WorkerChange) -> Decision<Self> {
        match change {}
    }

    fn apply(_state: &mut WorkerState, write: &Write<WorkerRecord>, _commit: u64) {
        match write {
            Write::Put(record) => match *record {},
            Write::Remove(key) => match *key {},
        }
    }
}

/// One record of the worker role: a variant for each kind, holding the kind's
/// message, as the schema's `Record` names them. The role keeps no kind yet.
#[derive(Clone, Debug)]
pub enum WorkerRecord {}

/// A record's key within the worker role.
#[derive(Clone, Debug)]
pub enum WorkerKey {}

impl Record for WorkerRecord {
    type Key = WorkerKey;
    const KINDS: &'static [&'static str] = &[];

    fn key(&self) -> WorkerKey {
        match *self {}
    }

    fn place(key: &WorkerKey) -> (&'static str, String) {
        match *key {}
    }

    fn encode(&self) -> Vec<u8> {
        match *self {}
    }

    fn decode(kind: &str, _key: &str, _value: &[u8]) -> Result<WorkerRecord, BoxError> {
        Err(format!("the worker role keeps no kind `{kind}`").into())
    }
}

/// The state that the worker role's decisions read: every record, by kind.
#[derive(Clone, Debug, Default)]
pub struct WorkerState {}

/// A change the worker role is asked to store.
pub enum WorkerChange {}

/// The worker role's reason for refusing a change.
#[derive(Debug)]
pub enum WorkerRefusal {}
