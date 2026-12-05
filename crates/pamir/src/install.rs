//! `pamir install` sets a host up to run Pamir. It writes the units of the
//! three services, which are compiled into the program, so that the program
//! is all a release ships. It enables no unit and starts none.
//!
//! The units name the program as `/usr/local/bin/pamir`, which is where it
//! has to be.

use std::{
    fs::{self, Permissions},
    io::{self, ErrorKind},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Where systemd looks for the units of what is installed under
/// `/usr/local`, from the root of the host's files.
const UNIT_DIRECTORY: &str = "usr/local/lib/systemd/system";

/// Each unit's file name and its contents.
const UNITS: [(&str, &str); 5] = [
    (
        "pamir-floor.service",
        include_str!("../../../systemd/pamir-floor.service"),
    ),
    (
        "pamir-registry.service",
        include_str!("../../../systemd/pamir-registry.service"),
    ),
    (
        "pamir-relay.service",
        include_str!("../../../systemd/pamir-relay.service"),
    ),
    (
        "pamir-relay.socket",
        include_str!("../../../systemd/pamir-relay.socket"),
    ),
    (
        "pamird.service",
        include_str!("../../../systemd/pamird.service"),
    ),
];

/// Runs `pamir install` for the host whose files are under `root`.
#[expect(
    clippy::print_stderr,
    reason = "a command, which reports to its terminal"
)]
pub(crate) fn run(root: &Path) -> ExitCode {
    match write_units(root) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Writes each unit under `root`, readable by all whatever the caller's
/// umask is, since systemd reads them and an operator may.
fn write_units(root: &Path) -> Result<(), String> {
    let directory = root.join(UNIT_DIRECTORY);
    make_directories(root, Path::new(UNIT_DIRECTORY))
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    for (name, contents) in UNITS {
        let path = directory.join(name);
        fs::write(&path, contents)
            .and_then(|()| fs::set_permissions(&path, Permissions::from_mode(0o644)))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

/// Makes each directory of `path` that `root` lacks. One that is already
/// there belongs to the host, and keeps its mode.
fn make_directories(root: &Path, path: &Path) -> io::Result<()> {
    let mut directory = PathBuf::from(root);
    for component in path {
        directory.push(component);
        match fs::create_dir(&directory) {
            Ok(()) => fs::set_permissions(&directory, Permissions::from_mode(0o755))?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
