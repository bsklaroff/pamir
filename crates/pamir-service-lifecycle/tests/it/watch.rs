use std::{
    error::Error,
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    },
};

use insta::assert_snapshot;
use pamir_service_lifecycle::{Also, Directory, Look, Watch, Watched};
use rustix::{
    fs::{CWD, FileType, Mode, mknodat},
    process::umask,
};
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
/// reported only where that was asked for. A file moved away is reported,
/// and so is one removed, which then reads as absent. A directory removed is
/// gone, though a `Directory` for it is kept, and the files removed with it
/// are not reported. A directory moved away is gone, and what changes in it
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

    fs::write(relay.join("pod.web.a.json.new"), "{}")?;
    fs::rename(
        relay.join("pod.web.a.json.new"),
        relay.join("pod.web.a.json"),
    )?;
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
        .open(relay.join("pod.web.a.json"))?
        .write_all(b" ")?;
    fs::write(logs.join("web.a.app.stdout"), "printed\n")?;
    writeln!(
        reported,
        "written in place: {}",
        describe(&watch.next().await?, &names)
    )?;

    fs::rename(
        relay.join("pod.web.a.json"),
        directory.path().join("away.json"),
    )?;
    writeln!(
        reported,
        "moved away: {}",
        describe(&watch.next().await?, &names)
    )?;

    fs::write(relay.join("pod.web.b.json"), "{}")?;
    fs::remove_file(relay.join("pod.web.b.json"))?;
    let removed = describe(&watch.next().await?, &names);
    let read = Directory::open(&relay)?.read(OsStr::new("pod.web.b.json"), 1024)?;
    writeln!(reported, "removed: {removed}, and then read: {read:?}")?;

    let kept = Directory::open(&logs)?;
    fs::remove_file(logs.join("web.a.app.stdout"))?;
    fs::remove_dir(&logs)?;
    fs::write(relay.join("pod.web.c.json.new"), "{}")?;
    fs::rename(
        relay.join("pod.web.c.json.new"),
        relay.join("pod.web.c.json"),
    )?;
    writeln!(
        reported,
        "logs removed, with a Directory for it kept: {}",
        describe(&watch.next().await?, &names)
    )?;
    drop(kept);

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
    fs::write(moved.join("pod.web.d.json.new"), "{}")?;
    fs::rename(
        moved.join("pod.web.d.json.new"),
        moved.join("pod.web.d.json"),
    )?;
    fs::write(relay.join("pod.web.e.json.new"), "{}")?;
    fs::rename(
        relay.join("pod.web.e.json.new"),
        relay.join("pod.web.e.json"),
    )?;
    writeln!(
        reported,
        "a file moved into the moved directory, and one into relay: {}",
        describe(&watch.next().await?, &names)
    )?;

    assert_snapshot!(reported, @"
    relay added: read all of relay
    moved into place: look at pod.web.a.json.new in relay; look at pod.web.a.json in relay
    logs added: read all of logs
    written in place: look at web.a.app.stdout in logs
    moved away: look at pod.web.a.json in relay
    removed: look at pod.web.b.json in relay, and then read: None
    logs removed, with a Directory for it kept: look at pod.web.c.json.new in relay; look at pod.web.c.json in relay; logs is gone
    moving added: read all of moving
    moving moved away: moving is gone
    a file moved into the moved directory, and one into relay: look at pod.web.e.json.new in relay; look at pod.web.e.json in relay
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

/// A file is read whole where it is a regular file within its limit. A name
/// that is not there gives nothing, and a link, a FIFO, a socket, and a file
/// past the limit are refused, the FIFO without waiting on a writer. A file
/// replaced takes the mode it is given whatever the umask, and leaves no
/// other name behind. A FIFO a stopped writer left at the other name is
/// removed, and not opened.
#[test]
fn reads_and_replaces_files() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path();
    fs::write(path.join("machine.json"), "{\"version\":1}")?;
    fs::write(path.join("large.json"), "x".repeat(1025))?;
    symlink(path.join("machine.json"), path.join("link.json"))?;
    mknodat(
        CWD,
        path.join("fifo.json"),
        FileType::Fifo,
        Mode::RUSR | Mode::WUSR,
        0,
    )?;
    mknodat(
        CWD,
        path.join("machine.json.new"),
        FileType::Fifo,
        Mode::RUSR | Mode::WUSR,
        0,
    )?;
    let _socket = UnixListener::bind(path.join("socket.json"))?;
    let opened = Directory::open(path)?;
    let mut read = String::new();
    for name in [
        "machine.json",
        "missing.json",
        "link.json",
        "fifo.json",
        "socket.json",
        "large.json",
    ] {
        match opened.read(OsStr::new(name), 1024) {
            Ok(Some(contents)) => writeln!(read, "{name}: {:?}", String::from_utf8(contents)?)?,
            Ok(None) => writeln!(read, "{name}: not there")?,
            Err(error) => writeln!(read, "{name}: {error}")?,
        }
    }
    // nextest, which runs the repository's tests, runs each test in a
    // process of its own, so the umask changes nothing else.
    umask(Mode::from_raw_mode(0o077));
    opened.replace(OsStr::new("machine.json"), b"{\"version\":2}", 0o640)?;
    let mode = fs::metadata(path.join("machine.json"))?
        .permissions()
        .mode()
        & 0o777;
    writeln!(
        read,
        "replaced: {:?}, mode {mode:o}",
        String::from_utf8(fs::read(path.join("machine.json"))?)?
    )?;
    writeln!(read, "names: {:?}", opened.names()?)?;
    assert_snapshot!(read, @r#"
    machine.json: "{\"version\":1}"
    missing.json: not there
    link.json: `link.json` is a link
    fifo.json: `fifo.json` is not a regular file
    socket.json: `socket.json` is not a regular file
    large.json: `large.json` is larger than 1024 bytes
    replaced: "{\"version\":2}", mode 640
    names: ["fifo.json", "large.json", "link.json", "machine.json", "socket.json"]
    "#);
    Ok(())
}
