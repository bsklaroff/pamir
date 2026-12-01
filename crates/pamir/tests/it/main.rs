//! Integration tests of `pamir`, which run the built program.

use std::{
    error::Error,
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    process::Command,
};

use insta::assert_snapshot;
use insta_cmd::{assert_cmd_snapshot, get_cargo_bin};
use tempfile::tempdir;

/// With no command it says which it takes, and fails.
#[test]
fn lists_its_commands() {
    assert_cmd_snapshot!(Command::new(get_cargo_bin("pamir")), @"
    success: false
    exit_code: 2
    ----- stdout -----

    ----- stderr -----
    A small, fast, security-minded container orchestrator

    Usage: pamir <COMMAND>

    Commands:
      daemon    Run pamird, the node's service, as its unit does
      relay     Run the relay, as its unit does
      registry  Run the registry, as its unit does
      install   Set this host up to run Pamir, by writing the services' units
      help      Print this message or the help of the given subcommand(s)

    Options:
      -h, --help     Print help
      -V, --version  Print version
    ");
}

/// `pamir install` writes every unit under the root it is given. A release
/// ships no unit files, so a unit left out of the program is one a host
/// never gets: each file under `systemd/` has to arrive as it is there.
///
/// What it makes is readable by all though the caller's umask allows less,
/// and a directory that was already there keeps the mode the host gave it.
/// It leaves nothing else under the root.
#[test]
fn install_writes_every_unit() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    fs::create_dir(root.path().join("usr"))?;
    fs::set_permissions(root.path().join("usr"), Permissions::from_mode(0o750))?;

    let mut install = Command::new("sh");
    install
        .arg("-c")
        .arg(r#"umask 077 && exec "$0" install --root "$1""#)
        .arg(get_cargo_bin("pamir"))
        .arg(root.path());
    assert_cmd_snapshot!(install, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    ");

    let mut installed = Vec::new();
    let mut directories = vec![root.path().to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let path = entry.path();
            let name = path.strip_prefix(root.path())?.display().to_string();
            installed.push((name, metadata.permissions().mode() & 0o7777));
            if metadata.is_dir() {
                directories.push(path);
            }
        }
    }
    installed.sort();
    let mut modes = String::new();
    for (path, mode) in &installed {
        modes.push_str(&format!("{mode:o} {path}\n"));
    }
    assert_snapshot!(modes, @"
    750 usr
    755 usr/local
    755 usr/local/lib
    755 usr/local/lib/systemd
    755 usr/local/lib/systemd/system
    644 usr/local/lib/systemd/system/pamir-floor.service
    644 usr/local/lib/systemd/system/pamir-registry.service
    644 usr/local/lib/systemd/system/pamir-relay.service
    644 usr/local/lib/systemd/system/pamir-relay.socket
    644 usr/local/lib/systemd/system/pamird.service
    ");

    for unit in fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../systemd"))? {
        let unit = unit?;
        let installed = root
            .path()
            .join("usr/local/lib/systemd/system")
            .join(unit.file_name());
        assert_eq!(
            fs::read_to_string(installed)?,
            fs::read_to_string(unit.path())?
        );
    }
    Ok(())
}
