use std::{error::Error, fmt::Write, path::Path};

use insta::assert_snapshot;
use pamir_database::{BoxError, Migration, Settings, StoredRecord, Tables};
use pamir_service_lifecycle::TestThreads;
use prost::Message;
use redb::{ReadableDatabase, TableDefinition, TableHandle};
use tempfile::tempdir_in;

use crate::records::{Change, Pod, Schema, open, pods};

const PODS: Migration = Migration::new("20261213120000_pods", [1; 32]);

/// Moves every pod into the namespace `default`. That changes its key, so
/// protobuf's own rules cannot carry it.
const IN_NAMESPACES: Migration =
    Migration::new("20261213121000_pods_in_namespaces", [1; 32]).with_function(in_namespaces);

fn in_namespaces(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    for record in tables.records("pod")? {
        let mut pod = Pod::decode(record.value.as_slice())?;
        pod.id = format!("default/{}", pod.id);
        tables.remove("pod", &record.key)?;
        tables.put(
            "pod",
            &StoredRecord {
                key: pod.id.clone(),
                commit: record.commit,
                value: pod.encode_to_vec(),
            },
        )?;
    }
    Ok(())
}

/// Puts a record, and then fails.
fn fails_part_way(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    tables.put(
        "pod",
        &StoredRecord {
            key: "half-done".to_owned(),
            commit: 0,
            value: Vec::new(),
        },
    )?;
    Err("the labels are not there".into())
}

/// Moves every record of the kind `legacy`, a kind the tests' records do not
/// name, into `pod`, and removes the kind. It also removes a record from
/// `archive`, a kind this store never held, which does nothing.
fn from_legacy(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    tables.remove("archive", "web-2")?;
    for record in tables.records("legacy")? {
        tables.put("pod", &record)?;
    }
    tables.remove_kind("legacy")?;
    Ok(())
}

/// Puts a pod under the key of another, as a migration that changed a key in
/// one place and not the other would.
fn misplaced(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    let pod = Pod {
        id: "web-8".to_owned(),
        spec: Vec::new(),
    };
    tables.put(
        "pod",
        &StoredRecord {
            key: "web-7".to_owned(),
            commit: 1,
            value: pod.encode_to_vec(),
        },
    )?;
    Ok(())
}

/// Puts a record that does not decode.
fn undecodable(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    tables.put(
        "pod",
        &StoredRecord {
            key: "web-9".to_owned(),
            commit: 0,
            value: vec![0xff, 0xff],
        },
    )?;
    Ok(())
}

/// Puts a record in the crate's own table.
fn into_meta(tables: &mut Tables<'_>) -> Result<(), BoxError> {
    tables.put(
        "meta",
        &StoredRecord {
            key: "name".to_owned(),
            commit: 0,
            value: b"another".to_vec(),
        },
    )?;
    Ok(())
}

struct One;

impl Schema for One {
    const MIGRATIONS: &'static [Migration] = &[PODS];
}

struct Two;

impl Schema for Two {
    const MIGRATIONS: &'static [Migration] = &[PODS, IN_NAMESPACES];
}

/// Its third migration fails after its second moved every pod.
struct FailingThird;

impl Schema for FailingThird {
    const MIGRATIONS: &'static [Migration] = &[
        PODS,
        IN_NAMESPACES,
        Migration::new("20261213122000_labels", [1; 32]).with_function(fails_part_way),
    ];
}

struct FromLegacy;

impl Schema for FromLegacy {
    const MIGRATIONS: &'static [Migration] = &[
        PODS,
        Migration::new("20261213123000_pods_from_legacy", [1; 32]).with_function(from_legacy),
    ];
}

/// Its second migration succeeds, and leaves a record that does not
/// decode.
struct Undecodable;

impl Schema for Undecodable {
    const MIGRATIONS: &'static [Migration] = &[
        PODS,
        Migration::new("20261213124000_undecodable", [1; 32]).with_function(undecodable),
    ];
}

/// Its second migration names the crate's own table.
struct IntoMeta;

impl Schema for IntoMeta {
    const MIGRATIONS: &'static [Migration] = &[
        PODS,
        Migration::new("20261213125000_into_meta", [1; 32]).with_function(into_meta),
    ];
}

/// Its second migration leaves a pod under another's key.
struct Misplaced;

impl Schema for Misplaced {
    const MIGRATIONS: &'static [Migration] = &[
        PODS,
        Migration::new("20261213130000_misplaced", [1; 32]).with_function(misplaced),
    ];
}

/// A branch's second migration, which `main` never merged.
struct Branch;

impl Schema for Branch {
    const MIGRATIONS: &'static [Migration] =
        &[PODS, Migration::new("20261213131000_pod_labels", [1; 32])];
}

/// `main`'s second migration, written at another time, under the same few
/// words as the branch's.
struct Main;

impl Schema for Main {
    const MIGRATIONS: &'static [Migration] =
        &[PODS, Migration::new("20261213132000_pod_labels", [1; 32])];
}

/// The branch's second migration, with its schema registered again under the
/// same id.
struct Registered;

impl Schema for Registered {
    const MIGRATIONS: &'static [Migration] =
        &[PODS, Migration::new("20261213131000_pod_labels", [2; 32])];
}

/// A pod as a later release might keep it, with a field the tests' records
/// do not know.
#[derive(Clone, PartialEq, Message)]
struct LaterPod {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(bytes = "vec", tag = "2")]
    spec: Vec<u8>,
    #[prost(string, tag = "3")]
    labels: String,
}

/// Opens the store at `path` under the schema `S`, stores a pod under each
/// of `ids`, and gives the schema versions of the open and the pods the store
/// holds, or the reason it was refused.
async fn opened<S: Schema>(path: &Path, ids: &[&str]) -> Result<String, Box<dyn Error>> {
    let threads = TestThreads::default();
    let seen = match open::<S>(&threads, Settings::new(path)).await {
        Ok((database, opened)) => {
            for id in ids {
                database
                    .change(Change::Add((*id).to_owned(), vec![0; 10]))
                    .await;
            }
            format!("{opened:?}, {}", pods(&database.snapshot()))
        }
        Err(error) => error.to_string(),
    };
    threads.finish().await;
    Ok(seen.replace(&path.display().to_string(), "<store>"))
}

/// A store made at the first schema version is migrated to the second at a
/// start. The migration rewrites every pod's key and keeps the commit that
/// wrote it. A program that knows only one migration refuses it, and changes
/// nothing in it.
#[tokio::test(flavor = "current_thread")]
async fn migrates_and_refuses_a_newer_store() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut seen = String::new();
    writeln!(
        seen,
        "made with one: {}",
        opened::<One>(&path, &["web-1", "web-2"]).await?
    )?;
    writeln!(
        seen,
        "opened with two: {}",
        opened::<Two>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened with one: {}",
        opened::<One>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened with two again: {}",
        opened::<Two>(&path, &[]).await?
    )?;
    assert_snapshot!(seen, @"
    made with one: Opened { found: 0 }, commit 2: [web-1@1, web-2@2]
    opened with two: Opened { found: 1 }, commit 2: [default/web-1@1, default/web-2@2]
    opened with one: `<store>/test.redb` is at schema version 2, after migration `20261213121000_pods_in_namespaces`, and this pamird knows 1
    opened with two again: Opened { found: 2 }, commit 2: [default/web-1@1, default/web-2@2]
    ");
    Ok(())
}

/// Migrations that fail part way change nothing: the second migration's moves
/// are undone with the third's record, and the schema version stays, so the
/// older program still opens the store.
#[tokio::test(flavor = "current_thread")]
async fn a_failing_migration_changes_nothing() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut seen = String::new();
    writeln!(
        seen,
        "made with one: {}",
        opened::<One>(&path, &["web-1"]).await?
    )?;
    writeln!(
        seen,
        "a failing third: {}",
        opened::<FailingThird>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened with one: {}",
        opened::<One>(&path, &[]).await?
    )?;
    assert_snapshot!(seen, @"
    made with one: Opened { found: 0 }, commit 1: [web-1@1]
    a failing third: `<store>/test.redb`'s migration 3 (`20261213122000_labels`) failed, and the store is as it was: the labels are not there
    opened with one: Opened { found: 1 }, commit 1: [web-1@1]
    ");
    Ok(())
}

/// A migration's writes are checked before its transaction commits: the first
/// state is read inside it, so a record left that does not decode, or one
/// under a key other than its own, refuses the migrations, and the older
/// program still opens the store as it was. A migration that names the
/// crate's own table fails with its number. A migration that moves a kind's
/// records and removes the kind leaves a store the newer program opens, with
/// the kind gone from the file, and no table made for a kind the store never
/// held.
#[tokio::test(flavor = "current_thread")]
async fn checks_a_migrations_writes_before_it_commits() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut seen = String::new();
    writeln!(
        seen,
        "made with one: {}",
        opened::<One>(&path, &["web-1"]).await?
    )?;
    writeln!(
        seen,
        "a record that does not decode: {}",
        opened::<Undecodable>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "a record under another's key: {}",
        opened::<Misplaced>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "a migration into meta: {}",
        opened::<IntoMeta>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened with one: {}",
        opened::<One>(&path, &[]).await?
    )?;
    let file = path.join("test.redb");
    let legacy = Pod {
        id: "web-2".to_owned(),
        spec: Vec::new(),
    };
    let mut value = 1_u64.to_le_bytes().to_vec();
    value.extend(legacy.encode_to_vec());
    let store = redb::Database::open(&file)?;
    let transaction = store.begin_write()?;
    transaction
        .open_table(TableDefinition::<&str, &[u8]>::new("legacy"))?
        .insert("web-2", value.as_slice())?;
    transaction.commit()?;
    drop(store);
    writeln!(
        seen,
        "a kind moved: {}",
        opened::<FromLegacy>(&path, &[]).await?
    )?;
    let store = redb::Database::open(&file)?;
    let mut tables: Vec<_> = store
        .begin_read()?
        .list_tables()?
        .map(|table| table.name().to_owned())
        .collect();
    tables.sort();
    writeln!(seen, "the store's tables: {tables:?}")?;
    assert_snapshot!(seen, @r#"
    made with one: Opened { found: 0 }, commit 1: [web-1@1]
    a record that does not decode: `<store>/test.redb`'s pod `web-9` does not decode: failed to decode Protobuf message: invalid varint
    a record under another's key: `<store>/test.redb` holds under pod `web-7` a record whose own place is pod `web-8`
    a migration into meta: `<store>/test.redb`'s migration 2 (`20261213125000_into_meta`) failed, and the store is as it was: a migration names the kind `meta`, which the store refuses
    opened with one: Opened { found: 1 }, commit 1: [web-1@1]
    a kind moved: Opened { found: 1 }, commit 1: [web-1@1, web-2@1]
    the store's tables: ["meta", "pod"]
    "#);
    Ok(())
}

/// A store a branch's build migrated is refused by `main`'s, though both are
/// at schema version 2 and both migrations say `pod-labels`: the store keeps
/// every migration's id and schema's hash, and an open checks each against
/// the program's. It is refused too by a build whose migration has the same id
/// and its schema registered again. The branch's build still opens it.
#[tokio::test(flavor = "current_thread")]
async fn refuses_a_store_from_another_branch() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut seen = String::new();
    writeln!(
        seen,
        "made by the branch: {}",
        opened::<Branch>(&path, &["web-1"]).await?
    )?;
    writeln!(
        seen,
        "opened by main: {}",
        opened::<Main>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened with the schema registered again: {}",
        opened::<Registered>(&path, &[]).await?
    )?;
    writeln!(
        seen,
        "opened by the branch: {}",
        opened::<Branch>(&path, &[]).await?
    )?;
    assert_snapshot!(seen, @"
    made by the branch: Opened { found: 0 }, commit 1: [web-1@1]
    opened by main: `<store>/test.redb`'s migration 2 is `20261213131000_pod_labels 0101010101010101010101010101010101010101010101010101010101010101`, and this pamird's is `20261213132000_pod_labels 0101010101010101010101010101010101010101010101010101010101010101`, each an id and its schema's hash: another branch's build wrote the store, the migrations were reordered, or a migration's schema was registered again
    opened with the schema registered again: `<store>/test.redb`'s migration 2 is `20261213131000_pod_labels 0101010101010101010101010101010101010101010101010101010101010101`, and this pamird's is `20261213131000_pod_labels 0202020202020202020202020202020202020202020202020202020202020202`, each an id and its schema's hash: another branch's build wrote the store, the migrations were reordered, or a migration's schema was registered again
    opened by the branch: Opened { found: 2 }, commit 1: [web-1@1]
    ");
    Ok(())
}

/// prost drops a field it does not know when it decodes, so an older program
/// would write a newer record back without it. That is why an open refuses a
/// store past the program's newest schema version. The day prost keeps unknown
/// fields, this test fails, and the fence may loosen.
#[test]
fn prost_drops_a_field_it_does_not_know() -> Result<(), Box<dyn Error>> {
    let later = LaterPod {
        id: "web-1".to_owned(),
        spec: Vec::new(),
        labels: "app=web".to_owned(),
    };
    let older = Pod::decode(later.encode_to_vec().as_slice())?;
    let written_back = LaterPod::decode(older.encode_to_vec().as_slice())?;
    assert_snapshot!(format!("labels after an older program wrote it back: {:?}", written_back.labels), @r#"labels after an older program wrote it back: """#);
    Ok(())
}
