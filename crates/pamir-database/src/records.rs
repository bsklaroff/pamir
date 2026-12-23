//! The role's side of this crate: its records, the state that its decisions
//! read, and how it decides a change.

use std::error::Error;

use crate::Tables;

/// An error a role's own code returns: a record that does not decode, or a
/// migration's function that fails.
pub type BoxError = Box<dyn Error + Send + Sync>;

/// A role's records, and the one state they make. The thread decides every
/// change against the state, one after another, stores what the change
/// writes, and then publishes the new state for the loop to read.
pub trait Records: 'static {
    /// The role's name, kept in the store. Another role's store is refused.
    const NAME: &'static str;

    /// Every migration of the records' schema, in order. A store's schema
    /// version is how many it has had, and the store keeps their ids. A
    /// migration merged to `main` is never edited or moved.
    const MIGRATIONS: &'static [Migration];

    /// One record the role keeps.
    type Record: Record;
    /// The state that the role's decisions read, built of persistent maps,
    /// such as `imbl`'s, so that a copy costs a pointer. It holds every record.
    type State: Clone + Default + Send + Sync + 'static;
    /// One thing the role asks to store.
    type Change: Send + 'static;
    /// The value in a stored change's answer.
    type Stored: Send + 'static;
    /// The role's reason for refusing a change.
    type Refusal: Send + 'static;

    /// Decides one change against the state, and names the records it writes.
    /// It reads no file and calls no one, and runs on the thread that commits,
    /// so it is short.
    fn decide(state: &Self::State, change: Self::Change) -> Decision<Self>;

    /// Takes one write into the state, with the number of the commit that made
    /// it. The state is built from writes alone, and does not depend on their
    /// order, since a start applies every record in the store's order.
    fn apply(state: &mut Self::State, write: &Write<Self::Record>, commit: u64);
}

/// The result of [`Records::decide`]: the value in a stored change's answer,
/// and the records it writes, or the role's refusal.
pub type Decision<R> =
    Result<(<R as Records>::Stored, Vec<Write<<R as Records>::Record>>), <R as Records>::Refusal>;

/// One record: a value of some kind, under a key.
pub trait Record: Clone + Send + Sync + 'static {
    /// The name of a record within the role.
    type Key: Clone + Send + Sync + 'static;

    /// Every kind of record the role keeps, each a table of the store. None is
    /// named `meta`, the crate's own table.
    const KINDS: &'static [&'static str];

    fn key(&self) -> Self::Key;
    /// A key's kind, and its text within that kind.
    fn place(key: &Self::Key) -> (&'static str, String);
    /// The record's value, as protobuf.
    fn encode(&self) -> Vec<u8>;
    /// A value read back from the store.
    fn decode(kind: &str, key: &str, value: &[u8]) -> Result<Self, BoxError>;
}

/// One record put, or one removed.
pub enum Write<R: Record> {
    Put(R),
    Remove(R::Key),
}

/// The function of a migration that protobuf's rules cannot carry. It changes
/// the records already stored, given the open write transaction's tables, and
/// reads nothing but the store.
pub type MigrationFunction = fn(&mut Tables<'_>) -> Result<(), BoxError>;

/// One migration of the records' schema. Its place in
/// [`Records::MIGRATIONS`] is its number, from 1, and the list's order is the
/// order migrations run in, whatever the times in their ids. A comment above
/// it names its change, so the list is the record of what changed.
pub struct Migration {
    pub(crate) id: &'static str,
    pub(crate) schema: [u8; 32],
    pub(crate) function: Option<MigrationFunction>,
}

impl Migration {
    /// A migration that protobuf's own rules carry, such as a field added, or
    /// one removed with its number reserved. It changes no record: its place
    /// keeps an older pamird, whose prost would drop a field it does not know,
    /// from writing a store that has had it.
    ///
    /// Its id names it among the list's migrations, and holds no line break,
    /// since the store keeps one migration to a line. The form of an id is
    /// otherwise the records' to set: this crate compares each id the store has
    /// had with the program's at the same place.
    ///
    /// `schema` is the SHA-256 hash of the role's schema as the migration
    /// registered it. The store keeps every migration's id and hash, and an
    /// open checks them against the program's, so a store is refused where a
    /// migration's schema was registered again under the same id.
    pub const fn new(id: &'static str, schema: [u8; 32]) -> Migration {
        Migration {
            id,
            schema,
            function: None,
        }
    }

    /// The migration's id.
    pub const fn id(&self) -> &'static str {
        self.id
    }

    /// The same migration, with a function that changes the stored records,
    /// where protobuf's rules cannot carry the change, such as a key that
    /// changes, a kind split in two, or a field whose type changes. A field
    /// removed that could hold a secret needs a function too: the store's
    /// rewrite copies records as bytes, so only a function that decodes and
    /// encodes each record drops the field's bytes.
    pub const fn with_function(self, function: MigrationFunction) -> Migration {
        Migration {
            function: Some(function),
            ..self
        }
    }
}
