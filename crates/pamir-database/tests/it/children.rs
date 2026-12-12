//! Tests that run themselves again as a child process: two killed while they
//! store changes, one of them while it rewrites its store, and one whose
//! writes the kernel refuses.

use std::{
    env,
    error::Error,
    future::pending,
    io::{BufRead, BufReader, Write, stdout},
    path::Path,
    process::{self, Command, Stdio},
};

use insta::assert_snapshot;
use pamir_database::{Outcome, Settings, TestDisk};
use pamir_service_lifecycle::TestThreads;
use rustix::process::{Pid, Resource, Signal, getrlimit, kill_process, setrlimit};
use tempfile::tempdir_in;
use tokio::signal::unix::{SignalKind, signal};
use tracing::subscriber::set_default;

use crate::{
    logged::Logged,
    records::{Change, Pods, listing, open},
};

/// Set in the environment of a test run again as a child. Its value is what
/// the child does, then a colon, then the database's path.
const CHILD: &str = "PAMIR_TEST_DATABASE_CHILD";

/// Runs the child a test asked for, on the test's own loop. The test then
/// exits.
async fn be_the_child(asked: &str) {
    let ran = match asked.split_once(':') {
        Some(("store", path)) => store(Path::new(path)).await,
        Some(("rewrite", path)) => rewrite(Path::new(path)).await,
        Some(("refused writes", path)) => refused_writes(Path::new(path)).await,
        _ => Err(format!("no such child: {asked}").into()),
    };
    if let Err(error) = ran {
        let _ = writeln!(stdout(), "the child failed: {error}");
    }
}

/// Stores changes one after another, and prints each one stored.
async fn store(path: &Path) -> Result<(), Box<dyn Error>> {
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(path)).await?;
    for n in 1..=40 {
        let id = format!("pod-{n:02}");
        if let Outcome::Stored(()) = database
            .change(Change::Add(id.clone(), vec![0; 6000]))
            .await
        {
            writeln!(stdout(), "stored {id}")?;
            stdout().flush()?;
        }
    }
    Ok(())
}

/// Stores a pod and removes the one before it, eleven times, and prints each
/// change answered. Each removal sets off a rewrite, since the bytes removed
/// reach the bytes live. Before the last removal it holds the disk's new
/// files, so that removal's rewrite stops at the first sync of its new file,
/// which it prints. A store has no rewrite under way once it has answered a
/// pod stored, so the hold catches no earlier rewrite.
async fn rewrite(path: &Path) -> Result<(), Box<dyn Error>> {
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(path).test_disk(disk.clone())).await?;
    let mut held = None;
    for n in 1..=11 {
        let id = format!("pod-{n:02}");
        if let Outcome::Stored(()) = database
            .change(Change::Add(id.clone(), vec![0; 6000]))
            .await
        {
            writeln!(stdout(), "stored {id}")?;
            stdout().flush()?;
        }
        if n == 11 {
            held = Some(disk.hold_new_files());
        }
        let before = format!("pod-{:02}", n - 1);
        if let Outcome::Stored(()) = database.change(Change::Remove(before.clone())).await {
            writeln!(stdout(), "removed {before}")?;
            stdout().flush()?;
        }
    }
    held.ok_or("no hold")?.recv()?;
    writeln!(stdout(), "held")?;
    stdout().flush()?;
    pending::<()>().await;
    Ok(())
}

/// Opens a store, then holds the size of the files the process writes, as a
/// disk that refuses writes would, and stores until the store fails.
async fn refused_writes(path: &Path) -> Result<(), Box<dyn Error>> {
    // A write past the limit ends the process by `SIGXFSZ` unless something
    // takes the signal, and then it fails, as a disk's write does.
    let _taken = signal(SignalKind::from_raw(Signal::XFSZ.as_raw()))?;
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(path)).await?;
    let mut limit = getrlimit(Resource::Fsize);
    limit.current = Some(128 * 1024);
    setrlimit(Resource::Fsize, limit)?;
    for n in 1..=40 {
        match database
            .change(Change::Add(format!("pod-{n:02}"), vec![0; 6000]))
            .await
        {
            Outcome::Stored(()) => {}
            other => {
                writeln!(stdout(), "the first change not stored: {other:?}")?;
                break;
            }
        }
    }
    writeln!(stdout(), "the database: {}", database.failed().await)?;
    writeln!(
        stdout(),
        "a change after: {:?}",
        database
            .change(Change::Add("after".to_owned(), vec![0; 10]))
            .await
    )?;
    threads.finish().await;
    Ok(())
}

/// A store whose process is killed while it stores changes holds every
/// change it answered as stored, once it is opened again.
#[tokio::test(flavor = "current_thread")]
async fn a_kill_loses_no_change_answered_as_stored() -> Result<(), Box<dyn Error>> {
    if let Some(asked) = env::var_os(CHILD) {
        be_the_child(&asked.to_string_lossy()).await;
        process::exit(0);
    }
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut child = Command::new(env::current_exe()?)
        .args([
            "children::a_kill_loses_no_change_answered_as_stored",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, format!("store:{}", path.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no standard output")?).lines();
    let mut printed = Vec::new();
    while printed.len() < 10 {
        let line = lines.next().ok_or("the child ended early")??;
        if let Some(id) = line.strip_prefix("stored ") {
            printed.push(id.to_owned());
        }
    }
    let pid = Pid::from_raw(i32::try_from(child.id())?).ok_or("no process id")?;
    kill_process(pid, Signal::KILL)?;
    child.wait()?;
    // Each line printed after the first ten, before the kill, is a change
    // answered as stored too.
    printed.extend(
        lines
            .map_while(Result::ok)
            .filter_map(|line| line.strip_prefix("stored ").map(str::to_owned)),
    );
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&path)).await?;
    let snapshot = database.snapshot();
    threads.finish().await;
    let lost: Vec<_> = printed
        .iter()
        .filter(|id| !snapshot.state().pods.contains_key(*id))
        .collect();
    assert_snapshot!(format!("changes answered as stored and not there: {lost:?}"), @"changes answered as stored and not there: []");
    Ok(())
}

/// A write the kernel refuses is a fault: the change that met it is answered
/// as not stored for a fault, the store's failure resolves with redb's
/// reason, and every later change is answered the same, since pamird is
/// ending.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_write_ends_the_database() -> Result<(), Box<dyn Error>> {
    if let Some(asked) = env::var_os(CHILD) {
        be_the_child(&asked.to_string_lossy()).await;
        process::exit(0);
    }
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let output = Command::new(env::current_exe()?)
        .args([
            "children::a_refused_write_ends_the_database",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, format!("refused writes:{}", path.display()))
        .stderr(Stdio::null())
        .output()?;
    let printed = String::from_utf8(output.stdout)?;
    let printed: String = printed
        .lines()
        .filter(|line| !line.starts_with("running ") && !line.is_empty())
        .map(|line| format!("{line}\n"))
        .collect();
    let printed = printed.replace(&path.display().to_string(), "<database>");
    assert_snapshot!(printed, @"
    the first change not stored: NotStored(Fault)
    the database: `<database>/test.redb` failed, so what it holds is known only by reading it again: I/O error: File too large (os error 27)
    a change after: NotStored(Fault)
    ");
    Ok(())
}

/// A store whose process is killed while it rewrites the store holds every
/// pod answered as stored and not since removed, and none answered as
/// removed. The child's disk holds the rewrite at its new file's first sync,
/// so the kill lands there, with the new file beside the store. The start
/// removes it.
#[tokio::test(flavor = "current_thread")]
async fn a_kill_during_a_rewrite_loses_nothing() -> Result<(), Box<dyn Error>> {
    if let Some(asked) = env::var_os(CHILD) {
        be_the_child(&asked.to_string_lossy()).await;
        process::exit(0);
    }
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let mut child = Command::new(env::current_exe()?)
        .args([
            "children::a_kill_during_a_rewrite_loses_nothing",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, format!("rewrite:{}", path.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut printed = Vec::new();
    for line in BufReader::new(child.stdout.take().ok_or("no standard output")?).lines() {
        let line = line?;
        if line == "held" {
            break;
        }
        printed.push(line);
    }
    let before = listing(&path)?;
    let pid = Pid::from_raw(i32::try_from(child.id())?).ok_or("no process id")?;
    kill_process(pid, Signal::KILL)?;
    child.wait()?;
    let removed: Vec<_> = printed
        .iter()
        .filter_map(|line| line.strip_prefix("removed "))
        .collect();
    let kept: Vec<_> = printed
        .iter()
        .filter_map(|line| line.strip_prefix("stored "))
        .filter(|id| !removed.contains(id))
        .collect();
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&path)).await?;
    let snapshot = database.snapshot();
    threads.finish().await;
    let pods = &snapshot.state().pods;
    let lost: Vec<_> = kept.iter().filter(|id| !pods.contains_key(**id)).collect();
    let back: Vec<_> = removed
        .iter()
        .filter(|id| pods.contains_key(**id))
        .collect();
    let seen = format!(
        "killed in the rewrite:\n{before}\nstored and not there: {lost:?}\nremoved and there: \
         {back:?}\n{}\n{}",
        listing(&path)?,
        logged.without_stalls()?
    )
    .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(seen, @"
    killed in the rewrite:
    test.redb 0600
    test.redb.new 0600

    stored and not there: []
    removed and there: []
    test.redb 0600

     INFO pamir_database::file: removed `<directory>/test/test.redb.new`, left by a pamird that did not finish writing the store
     INFO pamir_database::file: opened `<directory>/test/test.redb` at schema version 1
    ");
    Ok(())
}
