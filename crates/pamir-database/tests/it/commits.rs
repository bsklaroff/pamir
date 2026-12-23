use std::{error::Error, fmt::Write, num::NonZeroUsize, sync::mpsc, time::Duration};

use insta::assert_snapshot;
use pamir_database::{Settings, TestDisk};
use pamir_service_lifecycle::TestThreads;
use tempfile::tempdir_in;
use tokio::{spawn, task::yield_now, time::sleep};
use tracing::subscriber::set_default;

use crate::{
    logged::Logged,
    records::{Change, Pods, listing, open, pods},
};

/// Changes handed while the thread is held share its commit, and each is
/// decided against the state the changes before it left: a second start
/// under one id is refused against the first, though neither was stored when
/// it was handed. A refusal stores nothing, and the changes around it stand.
/// Once an answer has resolved, the snapshot holds its change, and a commit
/// of refusals alone stores nothing and takes no number.
#[tokio::test(flavor = "current_thread")]
async fn decides_each_change_against_the_ones_before_it() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(directory.path().join("test"))).await?;
    let (release, held) = mpsc::channel();
    let answers = [
        database.change(Change::Hold(held)),
        database.change(Change::Add("web-1".to_owned(), vec![0; 10])),
        database.change(Change::Add("web-1".to_owned(), vec![1; 10])),
        database.change(Change::Remove("nowhere".to_owned())),
        database.change(Change::Add("web-2".to_owned(), vec![0; 10])),
    ];
    let mut seen = String::new();
    writeln!(seen, "while held: {}", pods(&database.snapshot()))?;
    drop(release);
    for answer in answers {
        writeln!(seen, "{:?}", answer.await)?;
    }
    writeln!(seen, "{}", pods(&database.snapshot()))?;
    let removed = database.change(Change::Remove("web-1".to_owned())).await;
    writeln!(seen, "{removed:?}: {}", pods(&database.snapshot()))?;
    let refused = database
        .change(Change::Add("web-2".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "{refused:?}: {}", pods(&database.snapshot()))?;
    threads.finish().await;
    assert_snapshot!(seen, @r#"
    while held: commit 0: []
    Stored(())
    Stored(())
    Refused("a pod has that id")
    Refused("no pod has that id")
    Stored(())
    commit 1: [web-1@1, web-2@1]
    Stored(()): commit 2: [web-2@1]
    Refused("a pod has that id"): commit 2: [web-2@1]
    "#);
    Ok(())
}

/// Fifty changes handed while the thread is held share one commit, while the
/// loop goes on running its other tasks. With the largest commit lowered to
/// four, ten changes take three commits, stored in the order handed. A change
/// whose answer was let go before the thread took it is stored all the same.
#[tokio::test(flavor = "current_thread")]
async fn commits_waiting_changes_together_in_order() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let mut seen = String::new();

    let (database, _) =
        open::<Pods>(&threads, Settings::new(directory.path().join("fifty"))).await?;
    let (release, held) = mpsc::channel();
    let mut answers = vec![database.change(Change::Hold(held))];
    answers
        .extend((2..=50).map(|n| database.change(Change::Add(format!("pod-{n:02}"), vec![0; 10]))));
    let other_task = spawn(async { "another task ran while the thread was held" }).await?;
    drop(release);
    for answer in answers {
        answer.await;
    }
    writeln!(seen, "{other_task}")?;
    let snapshot = database.snapshot();
    writeln!(
        seen,
        "fifty changes: commit {}, {} pods",
        snapshot.commit(),
        snapshot.state().pods.len()
    )?;

    let largest = NonZeroUsize::new(4).ok_or("four is not zero")?;
    let settings = Settings::new(directory.path().join("four")).largest_commit(largest);
    let (database, _) = open::<Pods>(&threads, settings).await?;
    let (release, held) = mpsc::channel();
    let mut answers = vec![database.change(Change::Hold(held))];
    answers
        .extend((1..=4).map(|n| database.change(Change::Add(format!("pod-{n:02}"), vec![0; 10]))));
    drop(database.change(Change::Add("let-go".to_owned(), vec![0; 10])));
    answers
        .extend((5..=8).map(|n| database.change(Change::Add(format!("pod-{n:02}"), vec![0; 10]))));
    drop(release);
    for answer in answers {
        answer.await;
    }
    writeln!(
        seen,
        "ten changes, commits of four: {}",
        pods(&database.snapshot())
    )?;
    threads.finish().await;
    assert_snapshot!(seen, @"
    another task ran while the thread was held
    fifty changes: commit 1, 49 pods
    ten changes, commits of four: commit 3: [let-go@2, pod-01@1, pod-02@1, pod-03@1, pod-04@2, pod-05@2, pod-06@2, pod-07@3, pod-08@3]
    ");
    Ok(())
}

/// A commit is two syncs: the new commit is synced before the byte that makes
/// it current is written and synced. One-phase commit would sync once. Fifty
/// changes held together share one commit, so they cost two syncs as well.
#[tokio::test(flavor = "current_thread")]
async fn a_commit_is_two_syncs_whatever_its_size() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let disk = TestDisk::default();
    let threads = TestThreads::default();
    let settings = Settings::new(directory.path().join("test")).test_disk(disk.clone());
    let (database, _) = open::<Pods>(&threads, settings).await?;
    let mut seen = String::new();
    let before = disk.syncs();
    database
        .change(Change::Add("web-1".to_owned(), vec![0; 10]))
        .await;
    writeln!(seen, "one change: {} syncs", disk.syncs() - before)?;
    let (release, held) = mpsc::channel();
    let mut answers = vec![database.change(Change::Hold(held))];
    answers
        .extend((1..=50).map(|n| database.change(Change::Add(format!("pod-{n:02}"), vec![0; 10]))));
    let before = disk.syncs();
    drop(release);
    for answer in answers {
        answer.await;
    }
    writeln!(seen, "fifty changes: {} syncs", disk.syncs() - before)?;
    threads.finish().await;
    assert_snapshot!(seen, @"
    one change: 2 syncs
    fifty changes: 2 syncs
    ");
    Ok(())
}

/// Changes still waiting when the queue is closed, as it is when pamird
/// stops, are each stored before the thread ends, and the closed store is one
/// file.
#[tokio::test(flavor = "current_thread")]
async fn stores_what_waits_when_the_queue_is_closed() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let path = directory.path().join("test");
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&path)).await?;
    let (release, held) = mpsc::channel();
    let answers = [
        database.change(Change::Hold(held)),
        database.change(Change::Add("web-1".to_owned(), vec![0; 10])),
        database.change(Change::Add("web-2".to_owned(), vec![0; 10])),
    ];
    let finished = threads.finish();
    let refused = database
        .change(Change::Add("web-3".to_owned(), vec![0; 10]))
        .await;
    drop(release);
    finished.await;
    let mut seen = String::new();
    for answer in answers {
        writeln!(seen, "{:?}", answer.await)?;
    }
    writeln!(seen, "handed once the queue was closed: {refused:?}")?;
    writeln!(seen, "{}", listing(&path)?)?;
    let threads = TestThreads::default();
    let (database, _) = open::<Pods>(&threads, Settings::new(&path)).await?;
    writeln!(seen, "opened again: {}", pods(&database.snapshot()))?;
    threads.finish().await;
    assert_snapshot!(seen, @"
    Stored(())
    Stored(())
    Stored(())
    handed once the queue was closed: NotStored(Stopping)
    test.redb 0600

    opened again: commit 1: [web-1@1, web-2@1]
    ");
    Ok(())
}

/// The loop logs once when the thread has answered nothing for five seconds
/// while a change waits, and once more when it answers. The clock is tokio's,
/// paused, so the five seconds pass at once.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn logs_a_stall_once_and_its_end() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(directory.path().join("test"))).await?;
    let (release, held) = mpsc::channel();
    let answer = database.change(Change::Hold(held));
    sleep(Duration::from_secs(6)).await;
    drop(release);
    answer.await;
    while !logged.text()?.contains("answered again") {
        yield_now().await;
    }
    threads.finish().await;
    let lines = logged
        .text()?
        .replace(&directory.path().display().to_string(), "<directory>");
    assert_snapshot!(lines, @"
    INFO pamir_database::file: made `<directory>/test/test.redb` at schema version 1
    WARN pamir_database::database: `<directory>/test/test.redb` has answered nothing for 5 s while a change waits: its disk is slow or has failed
    WARN pamir_database::database: `<directory>/test/test.redb` answered again, after 6 s without an answer while a change waited
    ");
    Ok(())
}
