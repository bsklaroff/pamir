//! The control role's records, and its state, `decide`, and `apply`. The
//! role keeps no kind of record yet.

use pamir_database::{BoxError, Decision, Migration, Record, Records, Write};

mod migrations;

/// The control role's schema, generated from `proto/pamir/records/control`:
/// `Record`, which names every kind, and each kind's message.
pub mod schema {
    include!(concat!(env!("OUT_DIR"), "/pamir.records.control.rs"));
}

/// The control role's records: their schema, and how a change to them is
/// decided.
pub struct Control;

impl Records for Control {
    const NAME: &'static str = "control";
    const MIGRATIONS: &'static [Migration] = migrations::MIGRATIONS;
    type Record = ControlRecord;
    type State = ControlState;
    type Change = ControlChange;
    type Stored = ();
    type Refusal = ControlRefusal;

    fn decide(_state: &ControlState, change: ControlChange) -> Decision<Self> {
        match change {}
    }

    fn apply(_state: &mut ControlState, write: &Write<ControlRecord>, _commit: u64) {
        match write {
            Write::Put(record) => match *record {},
            Write::Remove(key) => match *key {},
        }
    }
}

/// One record of the control role: a variant for each kind, holding the kind's
/// message, as the schema's `Record` names them. The role keeps no kind yet.
#[derive(Clone, Debug)]
pub enum ControlRecord {}

/// A record's key within the control role.
#[derive(Clone, Debug)]
pub enum ControlKey {}

impl Record for ControlRecord {
    type Key = ControlKey;
    const KINDS: &'static [&'static str] = &[];

    fn key(&self) -> ControlKey {
        match *self {}
    }

    fn place(key: &ControlKey) -> (&'static str, String) {
        match *key {}
    }

    fn encode(&self) -> Vec<u8> {
        match *self {}
    }

    fn decode(kind: &str, _key: &str, _value: &[u8]) -> Result<ControlRecord, BoxError> {
        Err(format!("the control role keeps no kind `{kind}`").into())
    }
}

/// The state that the control role's decisions read: every record, by kind.
#[derive(Clone, Debug, Default)]
pub struct ControlState {}

/// A change the control role is asked to store.
pub enum ControlChange {}

/// The control role's reason for refusing a change.
#[derive(Debug)]
pub enum ControlRefusal {}
