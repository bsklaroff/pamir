//! Integration tests of netshim. Most run its library on the test's own loop,
//! with the test as the relay and as the pod's programs, over real sockets in
//! a temporary directory. The tests in `program` run the built program.

mod control;
mod deliveries;
mod names;
mod program;
mod rules;
mod upstreams;

use std::{
    error::Error,
    fmt::Write as _,
    fs, io,
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        unix::fs::{FileTypeExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use pamir_identifiers::RelaySocket;
use pamir_netshim::{Egress, Netshim, Pod, StartError};
use pamir_wire_protocol::{
    definitions::Definitions,
    frame::{NetshimControl, RelayControl, RelayOpen, Version},
    socket::{read_frame, write_all},
};
use rustix::{
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    task::{spawn_local, yield_now},
    time::sleep,
};

/// A pod's two directories in one temporary directory: `netshim`, the netshim
/// directory, and `run`, its `/run/pod`.
struct Directories {
    _root: TempDir,
    netshim: PathBuf,
    run: PathBuf,
}

fn directories() -> io::Result<Directories> {
    let root = tempdir()?;
    let netshim = root.path().join("netshim");
    let run = root.path().join("run");
    fs::create_dir(&netshim)?;
    fs::create_dir(&run)?;
    Ok(Directories {
        _root: root,
        netshim,
        run,
    })
}

/// Starts netshim's library for a pod of `definitions`, and serves it on the
/// test's local set until the test ends.
fn serve(
    directories: &Directories,
    definitions: Definitions,
    egress: Option<Egress>,
) -> Result<(), StartError> {
    let netshim = Netshim::start(Pod {
        netshim_directory: directories.netshim.clone(),
        files: directories.run.clone(),
        definitions,
        own_kernel: false,
        egress,
    })?;
    spawn_local(netshim.serve());
    Ok(())
}

/// Opens a connection into the pod as the relay does: connects to
/// `ingress.sock`, and writes `frame`.
async fn open(directories: &Directories, frame: &RelayOpen) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(directories.netshim.join(RelaySocket::Ingress.file())).await?;
    let mut bytes = Vec::new();
    frame.write(Version::CURRENT, &mut bytes);
    write_all(&stream, &bytes).await?;
    Ok(stream)
}

/// Sends a control message, as the relay does.
async fn send(control: &UnixStream, message: &RelayControl) -> io::Result<()> {
    let mut bytes = Vec::new();
    message.write(Version::CURRENT, &mut bytes);
    write_all(control, &bytes).await
}

/// Reads netshim's next control message.
async fn message(control: &UnixStream) -> Result<NetshimControl, Box<dyn Error>> {
    let (header, fields) = read_frame(control, NetshimControl::header, None).await?;
    Ok(header.fields(fields.as_slice())?)
}

/// Reads netshim's control messages up to and with `ListenersReported`, one
/// to a line.
async fn report(control: &UnixStream) -> Result<String, Box<dyn Error>> {
    let mut report = String::new();
    loop {
        let message = message(control).await?;
        writeln!(report, "{message:?}")?;
        if message == NetshimControl::ListenersReported {
            return Ok(report);
        }
    }
}

/// Waits until every task on the loop waits for something outside it. A test
/// that calls it stops the clock. The stopped clock moves only once every
/// task waits, so a second on it passes once netshim has done all it can.
async fn idle() {
    sleep(Duration::from_secs(1)).await;
}

/// Reads until the end, or a reset, and returns what was read before it.
async fn read_to_end(stream: &mut UnixStream) -> Vec<u8> {
    let mut read = Vec::new();
    let mut buffer = [0; 4096];
    while let Ok(count) = stream.read(&mut buffer).await
        && count > 0
    {
        read.extend_from_slice(buffer.get(..count).unwrap_or_default());
    }
    read
}

/// The notices of one directory, as a watcher such as the relay sees them.
struct Notices {
    inotify: OwnedFd,
}

impl Notices {
    fn new(directory: &Path) -> io::Result<Notices> {
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &inotify,
            directory,
            WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO,
        )?;
        Ok(Notices { inotify })
    }

    /// Waits for a notice that names `file`, letting the loop turn between
    /// looks, and returns every notice up to it, one to a line. The loop is
    /// never idle while this waits, so a stopped clock does not move: a test
    /// that waits for a file that only a timer brings sleeps, and then reads
    /// [`Notices::so_far`].
    async fn until(&mut self, file: &str) -> io::Result<String> {
        let mut notices = String::new();
        loop {
            let (more, found) = self.read(&mut notices, Some(file))?;
            if found {
                return Ok(notices);
            }
            if !more {
                yield_now().await;
            }
        }
    }

    /// The notices so far, one to a line, without waiting.
    fn so_far(&mut self) -> io::Result<String> {
        let mut notices = String::new();
        while self.read(&mut notices, None)?.0 {}
        Ok(notices)
    }

    /// Reads the notices waiting, up to one that names `file`. Returns
    /// whether more may be waiting, and whether that notice was read.
    fn read(&mut self, notices: &mut String, file: Option<&str>) -> io::Result<(bool, bool)> {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut reader = inotify::Reader::new(&self.inotify, &mut buffer);
        loop {
            let event = match reader.next() {
                Ok(event) => event,
                Err(Errno::AGAIN) => return Ok((false, false)),
                Err(error) => return Err(error.into()),
            };
            let name = event
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let events = event.events();
            let what = if events.contains(ReadFlags::CREATE) {
                "made"
            } else if events.contains(ReadFlags::DELETE) {
                "removed"
            } else if events.contains(ReadFlags::MOVED_FROM) {
                "moved away"
            } else {
                "moved in"
            };
            writeln!(notices, "{what} {name}").map_err(io::Error::other)?;
            if file == Some(name.as_str()) {
                return Ok((true, true));
            }
            if reader.is_buffer_empty() {
                return Ok((true, false));
            }
        }
    }
}

/// `bytes` in hex, sixteen to a line.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for line in bytes.chunks(16) {
        let line: Vec<String> = line.iter().map(|byte| format!("{byte:02x}")).collect();
        text.push_str(&line.join(" "));
        text.push('\n');
    }
    text
}

/// Every file under `root`, sorted, each with its mode and kind.
fn tree(root: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let kind = if metadata.is_dir() {
                directories.push(path.clone());
                "directory"
            } else if metadata.file_type().is_socket() {
                "socket"
            } else {
                "file"
            };
            files.push(format!(
                "{:o} {kind} {}",
                metadata.permissions().mode() & 0o7777,
                path.strip_prefix(root).unwrap_or(&path).display()
            ));
        }
    }
    files.sort_by(|first, second| first.split(' ').nth(2).cmp(&second.split(' ').nth(2)));
    Ok(files.join("\n"))
}
