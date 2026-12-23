use std::{error::Error, fmt::Write, fs, sync::mpsc};

use insta::assert_snapshot;
use pamir_database::{Settings, TestDisk};
use pamir_service_lifecycle::TestThreads;
use tempfile::tempdir_in;
use tracing::subscriber::set_default;

use crate::{
    logged::Logged,
    records::{Change, Pods, open, pods},
};

/// A commit that meets a full disk stores nothing, so every change of it is
/// answered as not stored, the held one and the small one among them. A
/// refusal in the commit is answered as not stored too, since it was decided
/// against a state that is gone. The last snapshot stands, with nothing of the
/// commit in it. The thread opens the store again, and a change is stored once
/// there is room. A line says so, after the one line at `error`.
#[tokio::test(flavor = "current_thread")]
async fn a_full_disk_stores_nothing_of_its_commit() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let settings = Settings::new(directory.path().join("test")).test_disk(disk.clone());
    let (database, _) = open::<Pods>(&threads, settings).await?;
    let mut seen = String::new();
    let before = database
        .change(Change::Add("before".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "before: {before:?}")?;
    disk.fill();
    let (release, held) = mpsc::channel();
    let answers = [
        database.change(Change::Hold(held)),
        database.change(Change::Add("small".to_owned(), vec![0; 10])),
        database.change(Change::Add("large-1".to_owned(), vec![0; 20000])),
        database.change(Change::Add("large-2".to_owned(), vec![0; 20000])),
        database.change(Change::Add("before".to_owned(), vec![0; 10])),
    ];
    drop(release);
    for answer in answers {
        writeln!(seen, "{:?}", answer.await)?;
    }
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    let again = database
        .change(Change::Add("large-3".to_owned(), vec![0; 20000]))
        .await;
    writeln!(seen, "full again: {again:?}")?;
    disk.make_room();
    let with_room = database
        .change(Change::Add("large-4".to_owned(), vec![0; 20000]))
        .await;
    writeln!(
        seen,
        "with room: {with_room:?}, {}",
        pods(&database.snapshot())
    )?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    before: Stored(())
    NotStored(Full)
    NotStored(Full)
    NotStored(Full)
    NotStored(Full)
    NotStored(Full)
    commit 1: [before@1]
    full again: NotStored(Full)
    with room: Stored(()), commit 2: [before@1, large-4@2]

     INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
    ERROR pamir_database::thread: `<directory>/test/test.redb` has no room: a commit of 5 was not stored, and none will be until there is room
     INFO pamir_database::thread: `<directory>/test/test.redb` has room again
    ");
    Ok(())
}

/// redb shrinks its file after a commit's last sync. A full disk met there
/// fails the call, though the commit is on disk. The store opened again holds
/// the commit, so its change is answered as stored, the snapshot holds it,
/// and no line says the disk has room. The store is opened on a full disk,
/// so that its start's rewrite fails and commits set off no rewrite for a
/// minute. A large pod removed then leaves free pages at the file's end, and a
/// later commit shrinks them away. The failed rewrite is tried again a minute
/// after the open, on tokio's real clock, so the test holds no rewrite while it
/// runs in well under that. A paused clock would move to the retry at once.
#[tokio::test(flavor = "current_thread")]
async fn a_full_disk_after_the_last_sync_keeps_the_commit() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    database
        .change(Change::Add("base".to_owned(), vec![0; 10]))
        .await;
    threads.finish().await;
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let disk = TestDisk::default();
    disk.fill();
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone())).await?;
    disk.make_room();
    let mut seen = String::new();
    let large = database
        .change(Change::Add("large".to_owned(), vec![0; 4_000_000]))
        .await;
    let removed = database.change(Change::Remove("large".to_owned())).await;
    writeln!(seen, "large: {large:?}, removed: {removed:?}")?;
    for n in 1..=10 {
        disk.fail_next_shrink();
        let stored = database
            .change(Change::Add(format!("small-{n:02}"), vec![0; 10]))
            .await;
        writeln!(seen, "small-{n:02}: {stored:?}")?;
        if logged.text()?.contains("so the commit stands") {
            break;
        }
    }
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    threads.finish().await;
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    writeln!(seen, "opened again: {}", pods(&database.snapshot()))?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    large: Stored(()), removed: Stored(())
    small-01: Stored(())
    small-02: Stored(())
    small-03: Stored(())
    small-04: Stored(())
    small-05: Stored(())
    commit 8: [base@1, small-01@4, small-02@5, small-03@6, small-04@7, small-05@8]
    opened again: commit 8: [base@1, small-01@4, small-02@5, small-03@6, small-04@7, small-05@8]

     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
     WARN pamir_database::thread: `<directory>/test/test.redb` has no room for its rewrite, so what was removed or replaced stays in the file: trying again in 1 min
     WARN pamir_database::thread: `<directory>/test/test.redb` met a full disk after commit 8 was on disk, so the commit stands
     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
    ");
    Ok(())
}

/// A sync that fails is a fault, since the commit may be on disk though it
/// was not answered: the change is answered as not stored for a fault, the
/// store's failure resolves with the reason, and every later change is
/// answered the same, since pamird is ending. The snapshot stays at the last
/// commit stored.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_sync_ends_the_database() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let store = directory.path().join("test");
    let (database, _) =
        open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone())).await?;
    let mut seen = String::new();
    let before = database
        .change(Change::Add("web-0".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "before: {before:?}")?;
    disk.fail_syncs();
    let failed = database
        .change(Change::Add("web-1".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "{failed:?}")?;
    writeln!(seen, "the database: {}", database.failed().await)?;
    let after = database
        .change(Change::Add("web-2".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "a change after: {after:?}")?;
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    threads.finish().await;
    let seen = seen.replace(&store.display().to_string(), "<store>");
    assert_snapshot!(seen, @"
    before: Stored(())
    NotStored(Fault)
    the database: `<store>/test.redb` failed, so what it holds is known only by reading it again: I/O error: Input/output error (os error 5)
    a change after: NotStored(Fault)
    commit 1: [web-0@1]
    ");
    Ok(())
}

/// The store opened again after a full disk is checked as at a start, so an
/// empty file found at its name is refused and never made a new store. A
/// commit that meets the full disk then ends the database.
#[tokio::test(flavor = "current_thread")]
async fn an_empty_file_at_the_reopen_is_a_fault() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let store = directory.path().join("test");
    let (database, _) =
        open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone())).await?;
    fs::write(store.join("empty"), "")?;
    fs::rename(store.join("empty"), store.join("test.redb"))?;
    disk.fill();
    let mut seen = String::new();
    let full = database
        .change(Change::Add("large".to_owned(), vec![0; 200_000]))
        .await;
    writeln!(seen, "{full:?}")?;
    writeln!(seen, "the database: {}", database.failed().await)?;
    threads.finish().await;
    let seen = seen.replace(&store.display().to_string(), "<store>");
    assert_snapshot!(seen, @"
    NotStored(Fault)
    the database: `<store>/test.redb` failed, so what it holds is known only by reading it again: it met a full disk, and did not open again: `<store>/test.redb` is empty, which no pamird leaves, so it is not taken for a new store
    ");
    Ok(())
}

/// A write to a kind the role's `KINDS` does not name is a fault in the role:
/// the next rewrite would leave the record behind after it was answered as
/// stored. The change and every later one are answered as not stored for a
/// fault.
#[tokio::test(flavor = "current_thread")]
async fn a_write_to_a_kind_not_named_ends_the_database() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let store = directory.path().join("test");
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    let mut seen = String::new();
    let stray = database
        .change(Change::Add("stray:web-1".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "{stray:?}")?;
    writeln!(seen, "the database: {}", database.failed().await)?;
    let after = database
        .change(Change::Add("web-2".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "a change after: {after:?}")?;
    threads.finish().await;
    let seen = seen.replace(&store.display().to_string(), "<store>");
    assert_snapshot!(seen, @"
    NotStored(Fault)
    the database: `<store>/test.redb` failed, so what it holds is known only by reading it again: a write names the kind `stray`, which the role's `KINDS` does not
    a change after: NotStored(Fault)
    ");
    Ok(())
}
