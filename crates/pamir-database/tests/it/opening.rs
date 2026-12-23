use std::{
    error::Error,
    fmt::Write,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

use insta::assert_snapshot;
use pamir_database::{Migration, Outcome, Settings};
use pamir_service_lifecycle::TestThreads;
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use rustix::fs::{CWD, FileType, Mode, mknodat};
use tempfile::tempdir_in;
use tracing::subscriber::set_default;

use crate::{
    logged::Logged,
    records::{Change, Pods, Schema, listing, open, pods},
};

/// The schema of another role's store, with a name of its own.
struct OtherRole;

impl Schema for OtherRole {
    const NAME: &'static str = "other";
    const MIGRATIONS: &'static [Migration] = &[Migration::new("20261213120000_pods", [1; 32])];
}

/// A table of the tests' records, as redb itself opens it.
const POD_TABLE: TableDefinition<'static, &'static str, &'static [u8]> =
    TableDefinition::new("pod");

/// A store is a directory of mode `0700` and one file in it of mode `0600`,
/// named for the role, whatever the umask, open or closed. A second opener is
/// refused at the directory's lock, before it touches a file, so it leaves
/// alone the file beside the store, since a rewrite may be under way there.
/// Opened again, the store gives the state it had and keeps its schema
/// version, and the file beside it is removed, since no thread writes it now.
#[tokio::test(flavor = "current_thread")]
async fn keeps_one_file_and_refuses_a_second_opener() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let mut seen = String::new();
    let threads = TestThreads::default();
    let (database, opened) = open::<Pods>(&threads, Settings::new(&store)).await?;
    writeln!(seen, "made: {opened:?}, {}", pods(&database.snapshot()))?;
    let stored = database
        .change(Change::Add("web-1".to_owned(), vec![0; 6000]))
        .await;
    writeln!(seen, "a change: {stored:?}")?;
    writeln!(
        seen,
        "open:\n{}{}",
        listing(directory.path())?,
        listing(&store)?
    )?;
    let new = store.join("test.redb.new");
    fs::write(&new, "a rewrite under way")?;
    fs::set_permissions(&new, fs::Permissions::from_mode(0o600))?;
    let second = open::<Pods>(&threads, Settings::new(&store)).await;
    let second = second.map(|_| ()).map_err(|error| error.to_string());
    writeln!(seen, "a second opener: {second:?}")?;
    let before = database.snapshot();
    threads.finish().await;
    writeln!(seen, "closed:\n{}", listing(&store)?)?;
    let threads = TestThreads::default();
    let (database, opened) = open::<Pods>(&threads, Settings::new(&store)).await?;
    let after = database.snapshot();
    writeln!(seen, "opened again: {opened:?}, {}", pods(&after))?;
    writeln!(
        seen,
        "the state read is the state decided: {}",
        before.state() == after.state()
    )?;
    threads.finish().await;
    let seen = seen.replace(&directory.path().display().to_string(), "<directory>");
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @r#"
    made: Opened { found: 0 }, commit 0: []
    a change: Stored(())
    open:
    test 0700
    test.redb 0600

    a second opener: Err("`<directory>/test` is locked by another program, such as a second pamird")
    closed:
    test.redb 0600
    test.redb.new 0600

    opened again: Opened { found: 1 }, commit 1: [web-1@1]
    the state read is the state decided: true

     INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
     INFO pamir_database::file: removed `<directory>/test/test.redb.new`, left by a pamird that did not finish writing the store
     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
    "#);
    Ok(())
}

/// A path that is not a store of its own is refused, whatever is there, and
/// keeps what it holds: redb may rewrite only its own bookkeeping in a file
/// it opened. At the store's directory: a link, and a file. At the store's
/// file: a link, a FIFO, since opening would wait on it, a directory, an empty
/// file, since no pamird leaves one, a file of anything else, another
/// program's redb store, the other role's store put in its place, a store
/// with a kind of record this pamird does not know, one with a record that
/// does not decode, one whose `meta` lost its migrations, and one with a
/// damaged page. At the name with `.new` after it: a directory, which a start
/// does not remove as it removes a file left there.
#[tokio::test(flavor = "current_thread")]
async fn refuses_what_is_not_a_store_of_its_own() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let at = |name: &str| directory.path().join(name);
    let file = |name: &str| directory.path().join(name).join("test.redb");
    fs::create_dir(at("target"))?;
    symlink(at("target"), at("linked-directory"))?;
    fs::write(at("file-directory"), "")?;
    for name in [
        "link",
        "fifo",
        "directory",
        "empty",
        "noise",
        "another",
        "other",
    ] {
        fs::create_dir(at(name))?;
    }
    fs::write(at("target").join("test.redb"), "")?;
    symlink(at("target").join("test.redb"), file("link"))?;
    mknodat(
        CWD,
        file("fifo"),
        FileType::Fifo,
        Mode::from_raw_mode(0o600),
        0,
    )?;
    fs::create_dir(file("directory"))?;
    fs::create_dir(at("new-directory"))?;
    fs::create_dir(at("new-directory").join("test.redb.new"))?;
    fs::write(file("empty"), "")?;
    fs::write(file("noise"), "this is no store\n".repeat(256))?;
    let another = redb::Database::create(file("another"))?;
    let transaction = another.begin_write()?;
    transaction
        .open_table(TableDefinition::<&str, &str>::new("note"))?
        .insert("text", "another program's")?;
    transaction.commit()?;
    drop(another);
    let threads = TestThreads::default();
    let (database, _) = open::<OtherRole>(&threads, Settings::new(at("other"))).await?;
    drop(database);
    for name in ["unknown", "undecodable", "no-migrations", "damaged"] {
        let (database, _) = open::<Pods>(&threads, Settings::new(at(name))).await?;
        database
            .change(Change::Add(
                "web-1".to_owned(),
                b"damage-marker".repeat(400),
            ))
            .await;
    }
    threads.finish().await;
    fs::rename(at("other").join("other.redb"), file("other"))?;
    let unknown = redb::Database::open(file("unknown"))?;
    let transaction = unknown.begin_write()?;
    transaction
        .open_table(TableDefinition::<&str, &[u8]>::new("node"))?
        .insert("node-1", [0_u8; 8].as_slice())?;
    transaction.commit()?;
    drop(unknown);
    let undecodable = redb::Database::open(file("undecodable"))?;
    let transaction = undecodable.begin_write()?;
    transaction
        .open_table(POD_TABLE)?
        .insert("web-2", [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff].as_slice())?;
    transaction.commit()?;
    drop(undecodable);
    let no_migrations = redb::Database::open(file("no-migrations"))?;
    let transaction = no_migrations.begin_write()?;
    transaction
        .open_table(TableDefinition::<&str, &[u8]>::new("meta"))?
        .remove("migrations")?;
    transaction.commit()?;
    drop(no_migrations);
    let mut damaged = fs::read(file("damaged"))?;
    let marker = damaged
        .windows(13)
        .position(|window| window == b"damage-marker")
        .ok_or("the store holds no marker")?;
    damaged
        .get_mut(marker..marker + 13)
        .ok_or("the marker is past the end")?
        .fill(0xff);
    fs::write(file("damaged"), damaged)?;
    let mut refused = String::new();
    let threads = TestThreads::default();
    for name in [
        "linked-directory",
        "file-directory",
        "link",
        "fifo",
        "directory",
        "new-directory",
        "empty",
        "noise",
        "another",
        "other",
        "unknown",
        "undecodable",
        "no-migrations",
        "damaged",
    ] {
        let opened = open::<Pods>(&threads, Settings::new(at(name))).await;
        let opened = opened.map(|_| ()).map_err(|error| error.to_string());
        writeln!(refused, "{name}: {opened:?}")?;
    }
    threads.finish().await;
    // A refused store is left as it was: redb still reads the undecodable
    // record.
    let undecodable = redb::Database::open(file("undecodable"))?;
    let left = undecodable
        .begin_read()?
        .open_table(POD_TABLE)?
        .get("web-2")?
        .map(|value| value.value().len());
    writeln!(refused, "the undecodable record, left: {left:?} bytes")?;
    let refused = refused.replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(refused, @r#"
    linked-directory: Err("`<directory>/linked-directory` is a symbolic link, and not a store's directory")
    file-directory: Err("`<directory>/file-directory` is a regular file, and not a store's directory")
    link: Err("`<directory>/link/test.redb` is a symbolic link, and not a store")
    fifo: Err("`<directory>/fifo/test.redb` is a FIFO, and not a store")
    directory: Err("`<directory>/directory/test.redb` is a directory, and not a store")
    new-directory: Err("`<directory>/new-directory/test.redb` cannot be opened: `<directory>/new-directory/test.redb.new` is a directory")
    empty: Err("`<directory>/empty/test.redb` is empty, which no pamird leaves, so it is not taken for a new store")
    noise: Err("`<directory>/noise/test.redb` cannot be opened: I/O error: Not a redb database: magic number mismatch")
    another: Err("`<directory>/another/test.redb` holds no role's name, so it is not a store of pamird's")
    other: Err("`<directory>/other/test.redb` is the store of `other`, and not of `test`")
    unknown: Err("`<directory>/unknown/test.redb` holds records of kind `node`, which this pamird does not know")
    undecodable: Err("`<directory>/undecodable/test.redb`'s pod `web-2` does not decode: failed to decode Protobuf message: invalid varint")
    no-migrations: Err("`<directory>/no-migrations/test.redb` is damaged: its `meta` holds no `migrations`")
    damaged: Err("`<directory>/damaged/test.redb` is damaged: Primary is corrupted despite 2-phase commit")
    the undecodable record, left: Some(10) bytes
    "#);
    Ok(())
}

/// A store's directory and file with wrong modes have them put back, as
/// pamird's start puts back the mode of a directory, and the lines at `warn`
/// say so. The file a start left when it was ended while it wrote a store is
/// removed.
#[tokio::test(flavor = "current_thread")]
async fn corrects_a_mode_and_removes_what_a_start_left() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    drop(database);
    threads.finish().await;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(store.join("test.redb"), fs::Permissions::from_mode(0o644))?;
    fs::write(store.join("test.redb.new"), "half written")?;
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let threads = TestThreads::default();
    let (database, opened) = open::<Pods>(&threads, Settings::new(&store)).await?;
    let stored = database
        .change(Change::Add("web-1".to_owned(), vec![0; 10]))
        .await;
    drop(database);
    threads.finish().await;
    let stored = match stored {
        Outcome::Stored(()) => "stored",
        Outcome::Refused(_) | Outcome::NotStored(_) => "not stored",
    };
    let seen = format!(
        "{opened:?}, a change {stored}\n{}{}\n{}",
        listing(directory.path())?,
        listing(&store)?,
        logged.without_stalls()?
    )
    .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(seen, @"
    Opened { found: 1 }, a change stored
    test 0700
    test.redb 0600

     WARN pamir_database::file: gave `<directory>/test` back its mode, 0700, in place of 0755
     INFO pamir_database::file: removed `<directory>/test/test.redb.new`, left by a pamird that did not finish writing the store
     WARN pamir_database::file: gave `<directory>/test/test.redb` back its mode, 0600, in place of 0644
     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
    ");
    Ok(())
}
