use std::{
    error::Error,
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

use insta::assert_snapshot;
use pamir_database::{Changes, NotStored, Role, Settings, TestDisk, answers, follow};
use pamir_service_lifecycle::TestThreads;
use tempfile::tempdir_in;
use tokio::{spawn, task::yield_now};

use crate::records::{Change, Pods, Test, open};

/// A role that counts the changes it acts on.
#[derive(Clone, Default)]
struct Counting(Arc<AtomicUsize>);

impl Role for Counting {
    type Records = Test<Pods>;

    fn act(&self, (): &()) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A reader whose changes the store does not answer reads no further than
/// its bound, so its peer keeps the rest. It reads on once the store answers,
/// and every change is acted on.
#[tokio::test(flavor = "current_thread")]
async fn reads_no_further_than_the_store_answers() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(directory.path().join("test"))).await?;
    let role = Counting::default();
    let changes = Arc::new(Changes::new(database));
    let (release, held) = mpsc::channel();
    let holding = changes.hand(&role, Change::Hold(held));
    let read = Arc::new(AtomicUsize::new(0));
    let (steps, due) = answers();
    let reading = spawn({
        let (role, changes, read) = (role.clone(), Arc::clone(&changes), Arc::clone(&read));
        async move {
            for number in 0..200 {
                read.fetch_add(1, Ordering::Relaxed);
                let change = Change::Add(format!("web-{number}"), Vec::new());
                if steps.send(changes.hand(&role, change)).await.is_err() {
                    return;
                }
            }
        }
    });
    let following = spawn(follow(due));
    for _ in 0..1000 {
        yield_now().await;
    }
    let mut seen = String::new();
    writeln!(
        seen,
        "while the store answers nothing: {} read, {} acted on",
        read.load(Ordering::Relaxed),
        role.0.load(Ordering::Relaxed)
    )?;
    drop(release);
    holding.await;
    reading.await?;
    writeln!(
        seen,
        "followed to the end: {:?}, {} acted on",
        following.await?,
        role.0.load(Ordering::Relaxed)
    )?;
    assert_snapshot!(seen, @"
    while the store answers nothing: 66 read, 0 acted on
    followed to the end: Ok(()), 201 acted on
    ");
    drop(changes);
    threads.finish().await;
    Ok(())
}

/// The first change of a stream that is not stored ends the following with its
/// failure, and the reader is told to read no more.
#[tokio::test(flavor = "current_thread")]
async fn follows_a_stream_to_its_first_failure() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (database, _) = open::<Pods>(
        &threads,
        Settings::new(directory.path().join("test")).test_disk(disk.clone()),
    )
    .await?;
    let role = Counting::default();
    let changes = Changes::new(database);
    disk.fill();
    let (steps, due) = answers();
    let following = spawn(follow(due));
    let mut number = 0;
    // A full disk still takes a commit into the pages that the store's file has
    // free, so the reader goes on until the follower takes no more.
    while steps
        .send(changes.hand(&role, Change::Add(format!("web-{number}"), vec![0; 4096])))
        .await
        .is_ok()
    {
        number += 1;
    }
    drop(steps);
    assert_eq!(following.await?, Err(NotStored::Full));
    drop(changes);
    threads.finish().await;
    Ok(())
}
