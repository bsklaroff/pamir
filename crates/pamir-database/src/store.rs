//! The store: a redb file. The crate reaches redb only here. Each kind of
//! record is a table, from the record's key as text to its value: the number
//! of the commit that last wrote it, 8 bytes, then the record's protobuf. A
//! `meta` table holds the role's name, the id and schema's hash of each
//! migration the store has had, and the number of the last commit.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::Display,
    fs::File,
};

use redb::{
    Builder, Database, DatabaseError, Error, ReadableDatabase, ReadableTable, Table,
    TableDefinition, TableError, TableHandle, WriteTransaction,
};

use crate::{
    BoxError, Migration, Record, Records, Settings, Write,
    disk::{Disk, Failure, Noted},
    file::Cause,
};

/// The size of each store's redb cache: pages read, and at most half of it
/// for a write transaction's changed pages, which beyond that go to the file
/// before the commit. It would be 1 GiB unless set, and what the thread
/// allocates stays locked. A rewrite holds two stores, so the thread's caches
/// reach 2 MiB. The store is read whole only when it is opened or rewritten,
/// and reads go to the kernel's page cache past this one.
const CACHE_BYTES: usize = 1024 * 1024;

/// The crate's own table.
const META: TableDefinition<'static, &'static str, &'static [u8]> = TableDefinition::new("meta");
const NAME: &str = "name";
const MIGRATIONS: &str = "migrations";
const COMMIT: &str = "commit";

/// The table of a kind of record.
fn table(kind: &str) -> TableDefinition<'_, &'static str, &'static [u8]> {
    TableDefinition::new(kind)
}

/// A value as the store keeps it: the commit's number, then the record.
pub(crate) fn joined(commit: u64, record: &[u8]) -> Vec<u8> {
    let mut value = Vec::with_capacity(8 + record.len());
    value.extend_from_slice(&commit.to_le_bytes());
    value.extend_from_slice(record);
    value
}

/// A value's commit number and record, unless it is too short to hold one.
pub(crate) fn split(value: &[u8]) -> Option<(u64, &[u8])> {
    let (commit, record) = value.split_first_chunk::<8>()?;
    Some((u64::from_le_bytes(*commit), record))
}

/// A length in bytes, as the tally counts it.
fn bytes(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

/// The crate's own keys beside the records: the role's name, the migrations
/// the store has had, in order, and the last commit's number. The store's
/// schema version is how many migrations it has had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    pub(crate) name: String,
    /// Each migration as [`entry`] writes it: its id and its schema's hash.
    pub(crate) migrations: Vec<String>,
    pub(crate) commit: u64,
}

impl Meta {
    /// The keys of a store at `R`'s newest schema version.
    pub(crate) fn newest<R: Records>(commit: u64) -> Meta {
        Meta {
            name: R::NAME.to_owned(),
            migrations: R::MIGRATIONS.iter().map(entry).collect(),
            commit,
        }
    }
}

/// A migration as `meta` keeps it: its id, a space, and its schema's hash in
/// lowercase hexadecimal.
pub(crate) fn entry(migration: &Migration) -> String {
    let mut entry = format!("{} ", migration.id);
    for byte in migration.schema {
        entry.push_str(&format!("{byte:02x}"));
    }
    entry
}

/// The bytes of values a commit wrote, and of the values it removed or
/// replaced, keys counted.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Sizes {
    pub(crate) added: u64,
    pub(crate) removed: u64,
}

/// One store, open, and locked against a second opener.
pub(crate) struct Store {
    database: Database,
    noted: Noted,
}

impl Store {
    /// Opens the store in `file`, or makes one where the file is empty, and
    /// checks every page. What its storage meets is noted in `noted`.
    pub(crate) fn open(
        file: File,
        noted: Noted,
        settings: &Settings,
    ) -> Result<Store, DatabaseError> {
        let database = Builder::new()
            .set_cache_size(CACHE_BYTES)
            .set_check_integrity_on_open(true)
            .create_with_backend(Disk::new(file, noted.clone(), settings))?;
        Ok(Store { database, noted })
    }

    /// Begins a write transaction with two-phase commit: its commit is synced
    /// before the byte that makes it current. Every write transaction begins
    /// here.
    pub(crate) fn begin(&self) -> Result<WriteTransaction, Error> {
        let mut transaction = self.database.begin_write()?;
        transaction.set_two_phase_commit(true);
        Ok(transaction)
    }

    /// Sorts the error of a write by what the storage noted.
    pub(crate) fn failure(&self, error: impl Display) -> Failure {
        self.noted.failure(error)
    }

    /// The crate's own keys, unless the store holds no role's name. A store
    /// with a name and without its migrations or its last commit is damaged:
    /// read as none, it would run every migration again, and number commits
    /// anew.
    pub(crate) fn meta(&self) -> Result<Option<Meta>, Cause> {
        let read = self.database.begin_read().map_err(Error::from)?;
        let meta = match read.open_table(META) {
            Ok(meta) => meta,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(Error::from(error).into()),
        };
        let Some(name) = meta.get(NAME)? else {
            return Ok(None);
        };
        let missing = |key| Cause::Damaged(format!("its `meta` holds no `{key}`"));
        let migrations = meta.get(MIGRATIONS)?.ok_or_else(|| missing(MIGRATIONS))?;
        let migrations = str::from_utf8(migrations.value())
            .map_err(|_| Cause::Damaged("its migrations are not text".to_owned()))?;
        let commit = meta
            .get(COMMIT)?
            .and_then(|value| value.value().first_chunk::<8>().copied())
            .map(u64::from_le_bytes)
            .ok_or_else(|| missing(COMMIT))?;
        Ok(Some(Meta {
            name: String::from_utf8_lossy(name.value()).into_owned(),
            migrations: migrations
                .split('\n')
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect(),
            commit,
        }))
    }

    /// Checks the store's migrations against the program's, runs every
    /// migration that is due, and reads every record into the first state.
    /// When migrations are due, it reads inside their write transaction,
    /// before it commits, so a migration that leaves a kind the role does not
    /// name, or a record that does not decode, changes nothing.
    pub(crate) fn first<R: Records>(&self, meta: Meta) -> Result<(Meta, R::State, u64), Cause> {
        for (index, (stored, program)) in meta.migrations.iter().zip(R::MIGRATIONS).enumerate() {
            let program = entry(program);
            if *stored != program {
                return Err(Cause::Diverged {
                    number: index + 1,
                    stored: stored.clone(),
                    program,
                });
            }
        }
        let done = meta.migrations.len();
        if done > R::MIGRATIONS.len() {
            let last = meta.migrations.last().map_or("", |last| {
                last.split_once(' ').map_or(last.as_str(), |(id, _)| id)
            });
            return Err(Cause::Newer {
                found: done,
                last: last.to_owned(),
                known: R::MIGRATIONS.len(),
            });
        }
        if done == R::MIGRATIONS.len() {
            let read = self.database.begin_read().map_err(Error::from)?;
            let names = read
                .list_tables()?
                .map(|table| table.name().to_owned())
                .collect::<Vec<_>>();
            let (state, live) =
                read_records::<R, _>(&names, |kind| Ok(read.open_table(table(kind))?))?;
            return Ok((meta, state, live));
        }
        let transaction = self.begin()?;
        let mut tables = Tables {
            transaction: &transaction,
        };
        for (index, migration) in R::MIGRATIONS.iter().enumerate().skip(done) {
            if let Some(function) = migration.function {
                function(&mut tables).map_err(|reason| Cause::Migration {
                    number: index + 1,
                    id: migration.id,
                    reason,
                })?;
            }
        }
        let names = transaction
            .list_tables()?
            .map(|table| table.name().to_owned())
            .collect::<Vec<_>>();
        let (state, live) =
            read_records::<R, _>(&names, |kind| Ok(transaction.open_table(table(kind))?))?;
        let meta = Meta::newest::<R>(meta.commit);
        write_meta(&transaction, &meta)?;
        transaction.commit().map_err(Error::from)?;
        Ok((meta, state, live))
    }

    /// Stores one commit's writes, and its number, in one write transaction.
    /// `sizes` counts every write, whether or not the commit returned, since a
    /// commit that failed may still be on disk.
    pub(crate) fn store<R: Record>(
        &self,
        commit: u64,
        writes: &[Write<R>],
        sizes: &mut Sizes,
    ) -> Result<(), Failure> {
        self.noted.clear();
        let transaction = self.begin().map_err(|error| self.failure(error))?;
        {
            let mut tables: BTreeMap<&str, Table<'_, &'static str, &'static [u8]>> =
                BTreeMap::new();
            for write in writes {
                let (kind, key, value) = match write {
                    Write::Put(record) => {
                        let (kind, key) = R::place(&record.key());
                        (kind, key, Some(joined(commit, &record.encode())))
                    }
                    Write::Remove(key) => {
                        let (kind, key) = R::place(key);
                        (kind, key, None)
                    }
                };
                // A kind outside `KINDS` would be stored and then left behind
                // by the next rewrite, so it is a fault in the role.
                if !R::KINDS.contains(&kind) {
                    return Err(Failure::Fault(format!(
                        "a write names the kind `{kind}`, which the role's `KINDS` does not"
                    )));
                }
                let records = match tables.entry(kind) {
                    Entry::Occupied(open) => open.into_mut(),
                    Entry::Vacant(closed) => closed.insert(
                        transaction
                            .open_table(table(kind))
                            .map_err(|error| self.failure(error))?,
                    ),
                };
                let old = match &value {
                    Some(value) => {
                        sizes.added += bytes(key.len()) + bytes(value.len());
                        records.insert(key.as_str(), value.as_slice())
                    }
                    None => records.remove(key.as_str()),
                }
                .map_err(|error| self.failure(error))?;
                if let Some(old) = old {
                    sizes.removed += bytes(key.len()) + bytes(old.value().len());
                }
            }
            transaction
                .open_table(META)
                .map_err(|error| self.failure(error))?
                .insert(COMMIT, commit.to_le_bytes().as_slice())
                .map_err(|error| self.failure(error))?;
        }
        transaction.commit().map_err(|error| self.failure(error))
    }

    /// Fills a store just made with every record of `from`, where there is
    /// one, and with `meta`, in one write transaction.
    pub(crate) fn fill(
        &self,
        from: Option<&Store>,
        kinds: &[&str],
        meta: &Meta,
    ) -> Result<(), Error> {
        self.noted.clear();
        let transaction = self.begin()?;
        if let Some(from) = from {
            let read = from.database.begin_read()?;
            for &kind in kinds {
                let records = match read.open_table(table(kind)) {
                    Ok(records) => records,
                    Err(TableError::TableDoesNotExist(_)) => continue,
                    Err(error) => return Err(error.into()),
                };
                let mut copy = transaction.open_table(table(kind))?;
                for entry in records.iter()? {
                    let (key, value) = entry?;
                    copy.insert(key.value(), value.value())?;
                }
            }
        }
        write_meta(&transaction, meta)?;
        transaction.commit()?;
        Ok(())
    }

    /// Closes the store. redb records where its free pages are as it closes.
    pub(crate) fn close(self) -> Result<(), DatabaseError> {
        self.database.close()
    }
}

/// Reads every record of the tables named `names` into a new state, and
/// counts the bytes they hold. A table of a kind the role does not name is
/// refused.
fn read_records<R: Records, T: ReadableTable<&'static str, &'static [u8]>>(
    names: &[String],
    mut open: impl FnMut(&'static str) -> Result<T, Error>,
) -> Result<(R::State, u64), Cause> {
    let kinds = <R::Record as Record>::KINDS;
    if let Some(unknown) = names
        .iter()
        .find(|name| name.as_str() != META.name() && !kinds.contains(&name.as_str()))
    {
        return Err(Cause::UnknownKind(unknown.clone()));
    }
    let mut state = R::State::default();
    let mut live = 0;
    for &kind in kinds {
        if !names.iter().any(|name| name == kind) {
            continue;
        }
        for entry in open(kind)?.iter()? {
            let (key, value) = entry?;
            let (key, value) = (key.value(), value.value());
            let (commit, record) = split(value).ok_or_else(|| {
                Cause::Damaged(format!("{kind} `{key}` holds no commit's number"))
            })?;
            let record =
                R::Record::decode(kind, key, record).map_err(|reason| Cause::Undecodable {
                    kind,
                    key: key.to_owned(),
                    reason,
                })?;
            // A migration writes records as bytes under keys it chooses. One
            // under a key other than its own would be filed in the state
            // under its own, and the two would disagree.
            let placed = R::Record::place(&record.key());
            if placed.0 != kind || placed.1 != key {
                return Err(Cause::Misplaced {
                    kind,
                    key: key.to_owned(),
                    placed,
                });
            }
            R::apply(&mut state, &Write::Put(record), commit);
            live += bytes(key.len()) + bytes(value.len());
        }
    }
    Ok((state, live))
}

/// Whether the store refuses a kind: an empty name, since redb cannot open
/// one, or the crate's own `meta`.
fn refused(kind: &str) -> bool {
    kind.is_empty() || kind == META.name()
}

/// Refuses a migration id that holds a line break, since `meta` keeps the
/// migrations one to a line. The form of an id is the records' to set.
pub(crate) fn check_migrations(migrations: &[Migration]) -> Result<(), Cause> {
    match migrations
        .iter()
        .find(|migration| migration.id.contains('\n'))
    {
        Some(migration) => Err(Cause::MigrationId(migration.id.to_owned())),
        None => Ok(()),
    }
}

/// Refuses a role's kinds that the store cannot keep apart: an empty name,
/// the crate's own `meta`, or a name given twice.
pub(crate) fn check_kinds(kinds: &[&str]) -> Result<(), Cause> {
    for (index, kind) in kinds.iter().enumerate() {
        if refused(kind) || kinds[..index].contains(kind) {
            return Err(Cause::Kind((*kind).to_owned()));
        }
    }
    Ok(())
}

/// Writes what the crate keeps, inside an open write transaction.
pub(crate) fn write_meta(transaction: &WriteTransaction, meta: &Meta) -> Result<(), Error> {
    let mut table = transaction.open_table(META)?;
    table.insert(NAME, meta.name.as_bytes())?;
    table.insert(MIGRATIONS, meta.migrations.join("\n").as_bytes())?;
    table.insert(COMMIT, meta.commit.to_le_bytes().as_slice())?;
    Ok(())
}

/// The tables of a migration's write transaction, by kind, with each value as
/// bytes. The first state is read in the same transaction, so a kind left
/// that the role does not name, or a record that does not decode, fails the
/// migrations and changes nothing.
pub struct Tables<'transaction> {
    transaction: &'transaction WriteTransaction,
}

/// One record as the store keeps it, for a migration to read and write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRecord {
    /// The record's key, as text.
    pub key: String,
    /// The number of the commit that last wrote it.
    pub commit: u64,
    /// The record's protobuf.
    pub value: Vec<u8>,
}

impl Tables<'_> {
    /// A kind's table, refusing an empty kind or `meta`, so that a migration
    /// that names one fails with its number.
    fn table(kind: &str) -> Result<TableDefinition<'_, &'static str, &'static [u8]>, BoxError> {
        if refused(kind) {
            return Err(
                format!("a migration names the kind `{kind}`, which the store refuses").into(),
            );
        }
        Ok(table(kind))
    }

    /// Every record of a kind, in the order of their keys, and none for a
    /// kind the store does not hold.
    pub fn records(&self, kind: &str) -> Result<Vec<StoredRecord>, BoxError> {
        let definition = Tables::table(kind)?;
        if !self.holds(kind)? {
            return Ok(Vec::new());
        }
        let records = self.transaction.open_table(definition)?;
        let mut all = Vec::new();
        for entry in records.iter()? {
            let (key, value) = entry?;
            let (commit, record) = split(value.value())
                .ok_or_else(|| format!("{kind} `{}` holds no commit's number", key.value()))?;
            all.push(StoredRecord {
                key: key.value().to_owned(),
                commit,
                value: record.to_owned(),
            });
        }
        Ok(all)
    }

    /// Puts a record, in place of any under its key.
    pub fn put(&mut self, kind: &str, stored: &StoredRecord) -> Result<(), BoxError> {
        let value = joined(stored.commit, &stored.value);
        self.transaction
            .open_table(Tables::table(kind)?)?
            .insert(stored.key.as_str(), value.as_slice())?;
        Ok(())
    }

    /// Removes a record, if it is there.
    pub fn remove(&mut self, kind: &str, key: &str) -> Result<(), BoxError> {
        let definition = Tables::table(kind)?;
        if self.holds(kind)? {
            self.transaction.open_table(definition)?.remove(key)?;
        }
        Ok(())
    }

    /// Whether the store holds a kind. Opening one it does not hold would
    /// make it.
    fn holds(&self, kind: &str) -> Result<bool, BoxError> {
        Ok(self
            .transaction
            .list_tables()?
            .any(|table| table.name() == kind))
    }

    /// Removes a whole kind, as a migration does once it has moved the kind's
    /// records elsewhere.
    pub fn remove_kind(&mut self, kind: &str) -> Result<(), BoxError> {
        self.transaction.delete_table(Tables::table(kind)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::{self, Write};

    use insta::assert_snapshot;

    use super::{check_kinds, check_migrations};
    use crate::Migration;

    /// A role's kinds are refused where the store could not keep them apart:
    /// an empty name, the crate's own `meta`, or a name given twice.
    #[test]
    fn refuses_kinds_the_store_cannot_keep_apart() -> Result<(), fmt::Error> {
        let mut seen = String::new();
        for kinds in [
            &["pod", "run"][..],
            &[],
            &["pod", ""],
            &["meta"],
            &["pod", "run", "pod"],
        ] {
            writeln!(seen, "{kinds:?}: {:?}", check_kinds(kinds))?;
        }
        assert_snapshot!(seen, @r#"
        ["pod", "run"]: Ok(())
        []: Ok(())
        ["pod", ""]: Err(Kind(""))
        ["meta"]: Err(Kind("meta"))
        ["pod", "run", "pod"]: Err(Kind("pod"))
        "#);
        Ok(())
    }

    /// A migration id with a line break is refused, since the store keeps
    /// one migration to a line. Any other id is the records' to set.
    #[test]
    fn refuses_a_migration_id_with_a_line_break() -> Result<(), fmt::Error> {
        let mut seen = String::new();
        for ids in [
            &["20261213120000_pods", "any other id, spaces and all"][..],
            &["20261213120000_pods", "pods\nruns"],
        ] {
            let migrations: Vec<_> = ids.iter().map(|id| Migration::new(id, [0; 32])).collect();
            writeln!(seen, "{ids:?}: {:?}", check_migrations(&migrations))?;
        }
        assert_snapshot!(seen, @r#"
        ["20261213120000_pods", "any other id, spaces and all"]: Ok(())
        ["20261213120000_pods", "pods\nruns"]: Err(MigrationId("pods\nruns"))
        "#);
        Ok(())
    }
}
