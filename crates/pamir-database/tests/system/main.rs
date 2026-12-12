//! System tests of `pamir-database`, on a filesystem that fills. Each
//! test is root of a user namespace that `rootlesskit` makes, and mounts in
//! the mount namespace it makes. `just test-system` runs them.

use std::{error::Error, fmt::Write, fs};

use insta::assert_snapshot;
use pamir_database::{Outcome, Settings};
use pamir_service_lifecycle::TestThreads;
use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};
use tempfile::tempdir_in;

#[path = "../it/records.rs"]
#[expect(
    dead_code,
    reason = "the integration tests' records, of which the system test uses a few"
)]
mod records;

use records::{Change, Pods, open};

/// Refuses to run outside a user namespace, where a test's mount would be the
/// machine's. The machine's first user namespace maps every user to itself.
fn refuse_outside_a_user_namespace() -> Result<(), Box<dyn Error>> {
    let map = fs::read_to_string("/proc/self/uid_map")?;
    if map.split_whitespace().eq(["0", "0", "4294967295"]) {
        return Err(
            "the system tests run as root of a user namespace: run them with \
                    `just test-system`"
                .into(),
        );
    }
    Ok(())
}

/// A filesystem that fills under a store gives the answers the test disk
/// gives in the integration tests: the commit that met the full filesystem is
/// not stored, nothing of it is in the last snapshot, the thread opens the
/// store again on the full filesystem, and a change is stored once there is
/// room again.
#[tokio::test(flavor = "current_thread")]
#[ignore = "needs a mount namespace of its own: `just test-system`"]
async fn a_full_filesystem_stores_nothing_of_its_commit() -> Result<(), Box<dyn Error>> {
    refuse_outside_a_user_namespace()?;
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    mount(
        "tmpfs",
        directory.path(),
        "tmpfs",
        MountFlags::empty(),
        c"size=1m,mode=0700",
    )?;
    // The room a filler takes is given back to show a change stored again.
    let filler = directory.path().join("filler");
    fs::write(&filler, vec![0_u8; 256 * 1024])?;
    let threads = TestThreads::default();
    let (database, _) =
        open::<Pods>(&threads, Settings::new(directory.path().join("test"))).await?;
    let mut seen = String::new();
    for n in 1..=100 {
        let id = format!("pod-{n:03}");
        match database
            .change(Change::Add(id.clone(), vec![0; 20000]))
            .await
        {
            Outcome::Stored(()) => {}
            outcome => {
                let there = database.snapshot().state().pods.contains_key(&id);
                writeln!(seen, "the first change not stored: {outcome:?}")?;
                writeln!(seen, "that change is there: {there:?}")?;
                break;
            }
        }
    }
    fs::remove_file(&filler)?;
    writeln!(
        seen,
        "with room: {:?}",
        database
            .change(Change::Add("after".to_owned(), vec![0; 20000]))
            .await
    )?;
    drop(database);
    threads.finish().await;
    unmount(directory.path(), UnmountFlags::DETACH)?;
    assert_snapshot!(seen, @"
    the first change not stored: NotStored(Full)
    that change is there: false
    with room: Stored(())
    ");
    Ok(())
}
