use std::{
    error::Error,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::Write as _,
};

use insta::assert_snapshot;
use pamir_service_lifecycle::{Also, Look, Watch, Watched};
use tempfile::tempdir;

/// Names the directories of a test in what it reports.
fn describe(looks: &[Look], names: &[(Watched, &str)]) -> String {
    let name = |watched: &Watched| {
        names
            .iter()
            .find(|(other, _)| other == watched)
            .map_or("another", |(_, name)| *name)
    };
    looks
        .iter()
        .map(|look| match look {
            Look::All(watched) => format!("read all of {}", name(watched)),
            Look::Name(watched, file) => format!("look at {} in {}", file.display(), name(watched)),
            Look::Gone(watched) => format!("{} is gone", name(watched)),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A directory is first reported as one to read whole, at the start and when
/// it is added later. A file moved into place is reported by both its
/// names, as one moved away from the other. A file written in place is
/// reported only where that was asked for. A file moved away is reported, and
/// so is one removed. A directory removed is gone, and the files removed with
/// it are not reported. A directory moved away is gone, and what changes in it
/// after is not reported.
///
/// A change that reports nothing is shown by one that reports, made after
/// it: events arrive in order.
#[tokio::test(flavor = "current_thread")]
async fn reports_what_changed() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let relay = directory.path().join("relay");
    let logs = directory.path().join("logs");
    fs::create_dir(&relay)?;
    fs::create_dir(&logs)?;
    let mut watch = Watch::new()?;
    let mut reported = String::new();

    let relay_watched = watch.add(&relay, Also::Nothing)?;
    writeln!(
        reported,
        "relay added: {}",
        describe(&watch.next().await?, &[(relay_watched, "relay")])
    )?;

    fs::write(relay.join("a.sock.new"), "{}")?;
    fs::rename(relay.join("a.sock.new"), relay.join("a.sock"))?;
    writeln!(
        reported,
        "moved into place: {}",
        describe(&watch.next().await?, &[(relay_watched, "relay")])
    )?;

    let logs_watched = watch.add(&logs, Also::Written)?;
    let names = [(relay_watched, "relay"), (logs_watched, "logs")];
    writeln!(
        reported,
        "logs added: {}",
        describe(&watch.next().await?, &names)
    )?;

    OpenOptions::new()
        .append(true)
        .open(relay.join("a.sock"))?
        .write_all(b" ")?;
    fs::write(logs.join("web.a.app.stdout"), "printed\n")?;
    writeln!(
        reported,
        "written in place: {}",
        describe(&watch.next().await?, &names)
    )?;

    fs::rename(relay.join("a.sock"), directory.path().join("away.json"))?;
    writeln!(
        reported,
        "moved away: {}",
        describe(&watch.next().await?, &names)
    )?;

    fs::write(relay.join("b.sock"), "{}")?;
    fs::remove_file(relay.join("b.sock"))?;
    writeln!(
        reported,
        "removed: {}",
        describe(&watch.next().await?, &names)
    )?;

    fs::remove_file(logs.join("web.a.app.stdout"))?;
    fs::remove_dir(&logs)?;
    fs::write(relay.join("c.sock.new"), "{}")?;
    fs::rename(relay.join("c.sock.new"), relay.join("c.sock"))?;
    writeln!(
        reported,
        "logs removed: {}",
        describe(&watch.next().await?, &names)
    )?;

    let moving = directory.path().join("moving");
    fs::create_dir(&moving)?;
    let moving_watched = watch.add(&moving, Also::Nothing)?;
    let names = [
        (relay_watched, "relay"),
        (logs_watched, "logs"),
        (moving_watched, "moving"),
    ];
    writeln!(
        reported,
        "moving added: {}",
        describe(&watch.next().await?, &names)
    )?;
    let moved = directory.path().join("moved");
    fs::rename(&moving, &moved)?;
    writeln!(
        reported,
        "moving moved away: {}",
        describe(&watch.next().await?, &names)
    )?;
    fs::write(moved.join("d.sock.new"), "{}")?;
    fs::rename(moved.join("d.sock.new"), moved.join("d.sock"))?;
    fs::write(relay.join("e.sock.new"), "{}")?;
    fs::rename(relay.join("e.sock.new"), relay.join("e.sock"))?;
    writeln!(
        reported,
        "a file moved into the moved directory, and one into relay: {}",
        describe(&watch.next().await?, &names)
    )?;

    assert_snapshot!(reported, @"
    relay added: read all of relay
    moved into place: look at a.sock.new in relay; look at a.sock in relay
    logs added: read all of logs
    written in place: look at web.a.app.stdout in logs
    moved away: look at a.sock in relay
    removed: look at b.sock in relay
    logs removed: look at c.sock.new in relay; look at c.sock in relay; logs is gone
    moving added: read all of moving
    moving moved away: moving is gone
    a file moved into the moved directory, and one into relay: look at e.sock.new in relay; look at e.sock in relay
    ");

    Ok(())
}

/// More events than the kernel queues, made before the first read, are
/// reported as one read of every directory on the instance. A directory
/// removed once the queue is full, whose own events the kernel throws away,
/// is reported gone. The test makes as many events as production allows,
/// since the limit is the kernel's and only root may lower it. A write
/// repeated to one file is one event, so the writes go to two files in turn.
#[tokio::test(flavor = "current_thread")]
async fn reports_an_overflow_as_all() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let logs = directory.path().join("logs");
    let relay = directory.path().join("relay");
    fs::create_dir(&logs)?;
    fs::create_dir(&relay)?;
    let mut watch = Watch::new()?;
    let logs_watched = watch.add(&logs, Also::Written)?;
    let relay_watched = watch.add(&relay, Also::Nothing)?;
    let names = [(logs_watched, "logs"), (relay_watched, "relay")];
    let added = describe(&watch.next().await?, &names);

    let queued: usize = fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")?
        .trim()
        .parse()?;
    let mut files = [
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("a"))?,
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("b"))?,
    ];
    for write in 0..=queued {
        files[write % 2].write_all(b".")?;
    }
    fs::remove_dir(&relay)?;
    // The overflow is the queue's last event, so the names queued ahead of it
    // come in the batches before it.
    let overflowed = loop {
        let looks = watch.next().await?;
        let overflow = looks.iter().any(|look| match look {
            Look::All(_) | Look::Gone(_) => true,
            Look::Name(..) => false,
        });
        if overflow {
            break describe(&looks, &names);
        }
    };
    assert_snapshot!(format!("added: {added}\noverflowed: {overflowed}"), @"
    added: read all of logs; read all of relay
    overflowed: read all of logs; relay is gone
    ");
    Ok(())
}
