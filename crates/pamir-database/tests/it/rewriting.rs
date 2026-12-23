use std::{
    error::Error, fmt::Write, fs, os::unix::fs::MetadataExt, path::Path, pin::pin, time::Duration,
};

use insta::assert_snapshot;
use pamir_database::{Settings, TestDisk};
use pamir_service_lifecycle::TestThreads;
use tempfile::tempdir_in;
use tokio::{
    select,
    task::yield_now,
    time::{pause, sleep},
};
use tracing::subscriber::set_default;

use crate::{
    logged::Logged,
    records::{Change, Pods, listing, open, pods},
};

/// A marker in a removed spec. The tests look for it in the store's file.
const MARKER: &[u8] = b"removed-secret-marker";

/// A day of tokio's clock, and a second more.
const A_DAY_LATER: Duration = Duration::from_secs(24 * 60 * 60 + 1);

/// Most of a day of tokio's clock.
const TWENTY_THREE_HOURS: Duration = Duration::from_secs(23 * 60 * 60);

/// Whether the store's file holds the marker.
fn holds_the_marker(file: &Path) -> Result<bool, Box<dyn Error>> {
    Ok(fs::read(file)?
        .windows(MARKER.len())
        .any(|window| window == MARKER))
}

/// Waits, without letting tokio's paused clock move, until the thread has
/// logged a line that holds `text`.
async fn logged_line(logged: &Logged, text: &str) -> Result<(), Box<dyn Error>> {
    while !logged.text()?.contains(text) {
        yield_now().await;
    }
    Ok(())
}

/// Waits for `answer` without letting the runtime idle, since an idle runtime
/// moves tokio's paused clock to its next timer, such as the watch on stalls.
async fn without_idling<T>(answer: impl Future<Output = T>) -> T {
    let mut answer = pin!(answer);
    loop {
        select! {
            biased;
            outcome = &mut answer => return outcome,
            () = yield_now() => {}
        }
    }
}

/// A record removed stays in the file until the store is rewritten. Once the
/// bytes removed reach the bytes live, the thread rewrites the store after
/// the commit, and the file holds no trace of the record. The new file is
/// renamed into place, so nothing is left beside it.
#[tokio::test(flavor = "current_thread")]
async fn rewrites_once_the_bytes_removed_reach_the_bytes_live() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let file = store.join("test.redb");
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    let mut seen = String::new();
    database
        .change(Change::Add("kept".to_owned(), vec![0; 1000]))
        .await;
    database
        .change(Change::Add("secret".to_owned(), MARKER.repeat(100)))
        .await;
    writeln!(seen, "stored: {}", holds_the_marker(&file)?)?;
    database.change(Change::Remove("secret".to_owned())).await;
    // The thread rewrites after it answers, and takes the next change once it
    // has rewritten.
    database.change(Change::Remove("nowhere".to_owned())).await;
    writeln!(seen, "removed and rewritten: {}", holds_the_marker(&file)?)?;
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    stored: true
    removed and rewritten: false
    commit 3: [kept@1]

     INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
     INFO pamir_database::thread: rewrote `<directory>/test/test.redb`, which now holds 1021 bytes of records
    ");
    Ok(())
}

/// A record removed while far more is live is rewritten away within a day of
/// its removal, and a second removal within that day does not put the rewrite
/// off. The store and the first removal run on the real clock. Then tokio's
/// clock is paused, so the day passes at once and nothing else moves it. The
/// second removal's answers are waited for without letting the runtime idle.
#[tokio::test(flavor = "current_thread")]
async fn rewrites_within_a_day_of_a_removal() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let file = store.join("test.redb");
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    let mut seen = String::new();
    database
        .change(Change::Add("kept".to_owned(), vec![0; 100_000]))
        .await;
    database
        .change(Change::Add("secret".to_owned(), MARKER.to_vec()))
        .await;
    database.change(Change::Remove("secret".to_owned())).await;
    writeln!(seen, "removed: {}", holds_the_marker(&file)?)?;
    pause();
    sleep(TWENTY_THREE_HOURS).await;
    let second =
        without_idling(database.change(Change::Add("second".to_owned(), MARKER.to_vec()))).await;
    let removed = without_idling(database.change(Change::Remove("second".to_owned()))).await;
    writeln!(
        seen,
        "23 hours later, a second removed: {second:?} {removed:?}, rewritten: {}",
        logged.text()?.contains("rewrote")
    )?;
    sleep(A_DAY_LATER - TWENTY_THREE_HOURS).await;
    logged_line(&logged, "rewrote").await?;
    writeln!(seen, "a day after the first: {}", holds_the_marker(&file)?)?;
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    removed: true
    23 hours later, a second removed: Stored(()) Stored(()), rewritten: false
    a day after the first: false
    commit 5: [kept@1]

     INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
     INFO pamir_database::thread: rewrote `<directory>/test/test.redb`, which now holds 100022 bytes of records
    ");
    Ok(())
}

/// A rewrite that meets a full disk leaves the store as it was, and is tried
/// again after a minute, then two, each failure logged at `warn`. Once there
/// is room, the next try rewrites the store. A `.new` that a failed try left,
/// where the disk refused its removal, is removed by the next try, and does
/// not end the database.
#[tokio::test(flavor = "current_thread")]
async fn tries_a_rewrite_again_after_a_full_disk() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let file = store.join("test.redb");
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone())).await?;
    let mut seen = String::new();
    database
        .change(Change::Add("kept".to_owned(), vec![0; 100_000]))
        .await;
    database
        .change(Change::Add("secret".to_owned(), MARKER.to_vec()))
        .await;
    database.change(Change::Remove("secret".to_owned())).await;
    disk.fill();
    pause();
    sleep(A_DAY_LATER).await;
    logged_line(&logged, "trying again in 1 min").await?;
    fs::write(store.join("test.redb.new"), "left by a failed try")?;
    sleep(Duration::from_secs(61)).await;
    logged_line(&logged, "trying again in 2 min").await?;
    writeln!(seen, "full: {}", holds_the_marker(&file)?)?;
    disk.make_room();
    sleep(Duration::from_secs(121)).await;
    logged_line(&logged, "rewrote").await?;
    writeln!(seen, "with room: {}", holds_the_marker(&file)?)?;
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    full: true
    with room: false
    commit 3: [kept@1]

     INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
     WARN pamir_database::thread: `<directory>/test/test.redb` has no room for its rewrite, so what was removed or replaced stays in the file: trying again in 1 min
     WARN pamir_database::thread: `<directory>/test/test.redb` has no room for its rewrite, so what was removed or replaced stays in the file: trying again in 2 min
     INFO pamir_database::thread: rewrote `<directory>/test/test.redb`, which now holds 100022 bytes of records
    ");
    Ok(())
}

/// A start whose rewrite meets a full disk keeps the store it opened, with
/// every record, and serves it. The rewrite is tried again after a minute,
/// and is made once there is room. A rewrite gives the store a new file, so
/// the file's inode says whether one was made.
#[tokio::test(flavor = "current_thread")]
async fn a_start_on_a_full_disk_keeps_its_store() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let file = store.join("test.redb");
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&store)).await?;
    database
        .change(Change::Add("kept".to_owned(), vec![0; 100_000]))
        .await;
    database
        .change(Change::Add("secret".to_owned(), MARKER.to_vec()))
        .await;
    database.change(Change::Remove("secret".to_owned())).await;
    threads.finish().await;
    let before = fs::metadata(&file)?.ino();
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let disk = TestDisk::default();
    disk.fill();
    let mut seen = String::new();
    let threads = TestThreads::default();
    let (database, opened) =
        open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone())).await?;
    writeln!(
        seen,
        "opened on a full disk: {opened:?}, {}",
        pods(&database.snapshot())
    )?;
    writeln!(
        seen,
        "the same file: {}",
        fs::metadata(&file)?.ino() == before
    )?;
    disk.make_room();
    pause();
    sleep(Duration::from_secs(61)).await;
    logged_line(&logged, "rewrote").await?;
    writeln!(
        seen,
        "with room, the same file: {}",
        fs::metadata(&file)?.ino() == before
    )?;
    threads.finish().await;
    let lines = logged
        .without_stalls()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(format!("{seen}\n{lines}"), @"
    opened on a full disk: Opened { found: 1 }, commit 3: [kept@1]
    the same file: true
    with room, the same file: false

     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
     WARN pamir_database::thread: `<directory>/test/test.redb` has no room for its rewrite, so what was removed or replaced stays in the file: trying again in 1 min
     INFO pamir_database::thread: rewrote `<directory>/test/test.redb`, which now holds 100022 bytes of records
    ");
    Ok(())
}

/// A start that finds no store, on a disk with no room for one, fails its
/// open, and leaves the directory as it found it: the new file it began is
/// removed. Once there is room, the next start makes the store.
#[tokio::test(flavor = "current_thread")]
async fn a_store_cannot_be_made_on_a_full_disk() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let store = directory.path().join("test");
    let disk = TestDisk::default();
    disk.fill();
    let mut seen = String::new();
    let threads = TestThreads::default();
    let full = open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone()))
        .await
        .map(|(_, opened)| opened)
        .map_err(|error| error.to_string());
    writeln!(seen, "on a full disk: {full:?}")?;
    writeln!(seen, "left: [{}]", listing(&store)?)?;
    disk.make_room();
    let with_room = open::<Pods>(&threads, Settings::new(&store).test_disk(disk.clone()))
        .await
        .map(|(_, opened)| opened)
        .map_err(|error| error.to_string());
    writeln!(seen, "with room: {with_room:?}")?;
    threads.finish().await;
    let seen = seen.replace(&store.display().to_string(), "<store>");
    assert_snapshot!(seen, @r#"
    on a full disk: Err("`<store>/test.redb` cannot be made, since its disk has no room")
    left: []
    with room: Ok(Opened { found: 0 })
    "#);
    Ok(())
}
