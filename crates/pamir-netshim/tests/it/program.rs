use std::{
    error::Error,
    fs::{self, File, Permissions},
    mem::MaybeUninit,
    os::unix::fs::PermissionsExt,
    process::Command,
    thread,
};

use insta::{Settings, assert_snapshot};
use insta_cmd::{assert_cmd_snapshot, get_cargo_bin};
use pamir_netshim::MAXIMUM_DEFINITIONS_LENGTH;
use pamir_wire_protocol::{
    definitions::{Definitions, Listener, ListenerForm},
    frame::Version,
};
use rustix::{
    fs::inotify::{self, CreateFlags, WatchFlags},
    process::{Pid, Signal, kill_process},
};

use crate::{directories, tree};

/// With no arguments it says which it takes, and fails.
#[test]
fn it_says_what_arguments_it_takes() {
    assert_cmd_snapshot!(Command::new(get_cargo_bin("pamir-netshim")), @"
    success: false
    exit_code: 2
    ----- stdout -----

    ----- stderr -----
    netshim cannot start: netshim takes two directories
    usage: pamir-netshim <netshim directory> <run/pod directory> [--own-kernel]
    ");
}

/// A definitions file that is not there, is cut short, holds a frame that
/// does not read, or is too large ends netshim with a line saying why, and
/// netshim binds nothing in either directory.
#[test]
fn it_refuses_definitions_it_cannot_read() -> Result<(), Box<dyn Error>> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"version \S+", "version [version]");
    let _settings = settings.bind_to_scope();
    let directories = directories()?;
    let netshim = || {
        let mut netshim = Command::new(get_cargo_bin("pamir-netshim"));
        netshim.arg(&directories.netshim).arg(&directories.run);
        netshim
    };
    assert_cmd_snapshot!(netshim(), @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim ended: cannot read the definitions: No such file or directory (os error 2)
    ");

    let mut bytes = Vec::new();
    Definitions::new(
        None,
        vec![Listener {
            name: "web".parse()?,
            form: ListenerForm::Path,
        }],
        Vec::new(),
    )?
    .write(Version::CURRENT, &mut bytes);
    let path = directories.netshim.join(Definitions::FILE_NAME);
    fs::write(&path, bytes.get(..bytes.len() - 1).unwrap_or_default())?;
    assert_cmd_snapshot!(netshim(), @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim ended: cannot read the definitions: the file ends within frame 1
    ");

    fs::write(&path, [1, 0x99, 0, 0])?;
    assert_cmd_snapshot!(netshim(), @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim ended: cannot read the definitions: frame 0: unknown frame kind 0x99
    ");

    File::create(&path)?.set_len(MAXIMUM_DEFINITIONS_LENGTH + 1)?;
    assert_cmd_snapshot!(netshim(), @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim ended: cannot read the definitions: the file has more than 262144 bytes
    ");

    fs::set_permissions(&path, Permissions::from_mode(0o644))?;
    assert_snapshot!(tree(&directories.netshim)?, @"644 file definitions");
    assert_snapshot!(tree(&directories.run)?, @"");
    Ok(())
}

/// Sent `SIGTERM` once `ingress.sock` is in place, netshim stops with
/// success, and prints its first line and the stop alone. A shell writes its own
/// process's number and then becomes netshim, so a thread of the test can
/// send the signal once a watch sees the socket.
#[test]
fn it_stops_when_asked() -> Result<(), Box<dyn Error>> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"version \S+", "version [version]");
    let _settings = settings.bind_to_scope();
    let directories = directories()?;
    let mut bytes = Vec::new();
    Definitions::new(None, Vec::new(), Vec::new())?.write(Version::CURRENT, &mut bytes);
    fs::write(directories.netshim.join(Definitions::FILE_NAME), bytes)?;
    let number = directories.netshim.join("number");
    let watch = inotify::init(CreateFlags::CLOEXEC)?;
    inotify::add_watch(&watch, &directories.netshim, WatchFlags::MOVED_TO)?;
    let stopper = {
        let number = number.clone();
        thread::Builder::new().spawn(move || -> Result<(), String> {
            let mut buffer = [MaybeUninit::uninit(); 1024];
            let mut reader = inotify::Reader::new(&watch, &mut buffer);
            loop {
                let event = reader.next().map_err(|error| error.to_string())?;
                if event
                    .file_name()
                    .is_some_and(|name| name.to_bytes() == b"ingress.sock")
                {
                    break;
                }
            }
            let number = fs::read_to_string(&number).map_err(|error| error.to_string())?;
            let pid = number
                .trim()
                .parse()
                .ok()
                .and_then(Pid::from_raw)
                .ok_or("no process number")?;
            kill_process(pid, Signal::TERM).map_err(|error| error.to_string())
        })?
    };

    let mut netshim = Command::new("sh");
    netshim
        .arg("-c")
        .arg(r#"echo $$ > "$0" && exec "$@""#)
        .arg(&number)
        .arg(get_cargo_bin("pamir-netshim"))
        .arg(&directories.netshim)
        .arg(&directories.run);
    assert_cmd_snapshot!(netshim, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim stopped, asked by SIGTERM
    ");
    stopper.join().map_err(|_| "the thread panicked")??;
    Ok(())
}

/// A netshim whose `/run/pod` goes away has lost its watch, and ends with a
/// line saying so and a failing status. A thread of the test removes the
/// directory once a watch sees `ingress.sock` in place.
#[test]
fn it_ends_when_its_watch_is_lost() -> Result<(), Box<dyn Error>> {
    let mut settings = Settings::clone_current();
    settings.add_filter(r"version \S+", "version [version]");
    let _settings = settings.bind_to_scope();
    let directories = directories()?;
    let mut bytes = Vec::new();
    Definitions::new(None, Vec::new(), Vec::new())?.write(Version::CURRENT, &mut bytes);
    fs::write(directories.netshim.join(Definitions::FILE_NAME), bytes)?;
    let watch = inotify::init(CreateFlags::CLOEXEC)?;
    inotify::add_watch(&watch, &directories.netshim, WatchFlags::MOVED_TO)?;
    let run = directories.run.clone();
    let remover = thread::Builder::new().spawn(move || -> Result<(), String> {
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut reader = inotify::Reader::new(&watch, &mut buffer);
        loop {
            let event = reader.next().map_err(|error| error.to_string())?;
            if event
                .file_name()
                .is_some_and(|name| name.to_bytes() == b"ingress.sock")
            {
                break;
            }
        }
        fs::remove_dir_all(&run).map_err(|error| error.to_string())
    })?;

    let mut netshim = Command::new(get_cargo_bin("pamir-netshim"));
    netshim.arg(&directories.netshim).arg(&directories.run);
    assert_cmd_snapshot!(netshim, @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    netshim is starting, version [version]
    netshim ended: cannot serve: the watch on /run/pod was lost
    ");
    remover.join().map_err(|_| "the thread panicked")??;
    Ok(())
}
