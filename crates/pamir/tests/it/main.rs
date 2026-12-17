//! Integration tests of `pamir`, which run the built program.

mod services;

use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt::Write,
    fs::{self, File, Permissions},
    io::{BufRead, BufReader, ErrorKind, Read},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink},
        net::UnixListener,
    },
    path::Path,
    process::{Command, Stdio},
};

use insta::{assert_snapshot, with_settings};
use insta_cmd::{assert_cmd_snapshot, get_cargo_bin};
use rustix::fs::{CWD, FileType, FlockOperation, Mode, flock, mknodat};
use tempfile::{TempDir, tempdir};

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
      install   Set this host up to run Pamir: write the services' units and pamird's settings, and start the services
      help      Print this message or the help of the given subcommand(s)

    Options:
      -h, --help     Print help
      -V, --version  Print version
    ");
}

/// `pamir install` writes every unit under the root it is given, with the
/// node's settings, the relay's user, and containerd's drop-in. A release
/// ships no unit files, so a unit left out of the program is one a host
/// never gets: each file under `systemd/` has to arrive as it is there.
///
/// What it makes is readable by all though the caller's umask allows less,
/// and a directory that was already there keeps the mode the host gave it.
/// It leaves nothing else under the root.
#[test]
fn install_writes_every_unit() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    fs::create_dir(root.path().join("usr"))?;
    fs::set_permissions(root.path().join("usr"), Permissions::from_mode(0o750))?;

    let mut install = Command::new("sh");
    install
        .arg("-c")
        .arg(r#"umask 077 && exec "$0" install --root "$1""#)
        .arg(get_cargo_bin("pamir"))
        .arg(root.path())
        .env("PATH", systemctl.path()?);
    assert_cmd_snapshot!(install, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");

    assert_snapshot!(systemctl.runs(root.path())?, @r#"
    systemd-sysusers --root [root] -
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    systemctl --root [root] enable pamird.service pamir-relay.service pamir-registry.service
    "#);
    assert_snapshot!(tree(root.path(), false)?, @"
    755 etc
    755 etc/pamir
    644 etc/pamir/pamird.conf
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    644 etc/systemd/system/containerd.service.d/pamir.conf
    755 etc/sysusers.d
    644 etc/sysusers.d/pamir.conf
    750 usr
    755 usr/local
    755 usr/local/lib
    755 usr/local/lib/systemd
    755 usr/local/lib/systemd/system
    644 usr/local/lib/systemd/system/pamir-registry.service
    644 usr/local/lib/systemd/system/pamir-relay.service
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

/// Stand-ins for `systemctl` and `systemd-sysusers`, first on the path a
/// test gives install. Each records its name and its run's arguments, one
/// run to a line, then what it read on its standard input, and changes
/// nothing.
struct FakeSystemd {
    directory: TempDir,
}

impl FakeSystemd {
    /// Stand-ins that have recorded no run, and succeed at each.
    fn new() -> Result<FakeSystemd, Box<dyn Error>> {
        FakeSystemd::with_endings("exit 0", "exit 0")
    }

    /// Stand-ins that have recorded no run, whose `systemctl` fails each
    /// run as systemctl fails on a file system it cannot write.
    fn failing() -> Result<FakeSystemd, Box<dyn Error>> {
        FakeSystemd::with_endings(
            "echo 'Failed to enable unit: Read-only file system' >&2\nexit 1",
            "exit 0",
        )
    }

    /// Stand-ins that have recorded no run, whose `systemd-sysusers` fails
    /// each run as it fails where it cannot take its lock.
    fn failing_sysusers() -> Result<FakeSystemd, Box<dyn Error>> {
        FakeSystemd::with_endings(
            "exit 0",
            "echo 'Failed to take /etc/passwd lock: Permission denied' >&2\nexit 1",
        )
    }

    /// Stand-ins whose `systemctl` ends with `systemctl` and whose
    /// `systemd-sysusers` ends with `sysusers`, after each records its run.
    fn with_endings(systemctl: &str, sysusers: &str) -> Result<FakeSystemd, Box<dyn Error>> {
        let directory = tempdir()?;
        let record = "#!/bin/sh\nprintf '%s %s\\n' \"$(basename \"$0\")\" \"$*\" >> \"$(dirname \"$0\")/runs\"\ncat >> \"$(dirname \"$0\")/runs\"\n";
        for (name, ending) in [("systemctl", systemctl), ("systemd-sysusers", sysusers)] {
            let program = directory.path().join(name);
            fs::write(&program, format!("{record}{ending}\n"))?;
            fs::set_permissions(&program, Permissions::from_mode(0o755))?;
        }
        Ok(FakeSystemd { directory })
    }

    /// The path, with the stand-in's directory first.
    fn path(&self) -> Result<OsString, Box<dyn Error>> {
        let mut path = self.directory.path().as_os_str().to_owned();
        path.push(":");
        path.push(env::var_os("PATH").ok_or("no PATH")?);
        Ok(path)
    }

    /// The runs recorded so far, with `root` shown as `[root]`.
    fn runs(&self, root: &Path) -> Result<String, Box<dyn Error>> {
        let runs = match fs::read_to_string(self.directory.path().join("runs")) {
            Ok(runs) => runs,
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(runs.replace(&root.display().to_string(), "[root]"))
    }
}

/// Every directory, file, and link under `directory`, sorted, each with its
/// mode and its path from `directory`, and each file followed by its text
/// where `texts` is true. A link is written as one, and not followed, and so
/// is a FIFO or a socket.
fn tree(directory: &Path, texts: bool) -> Result<String, Box<dyn Error>> {
    let mut found = Vec::new();
    let mut directories = vec![directory.to_path_buf()];
    while let Some(walked) = directories.pop() {
        for entry in fs::read_dir(&walked)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                directories.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    let mut text = String::new();
    for path in found {
        let metadata = fs::symlink_metadata(&path)?;
        let shown = path.strip_prefix(directory)?.display();
        let kind = metadata.file_type();
        if kind.is_symlink() {
            writeln!(text, "link {shown}")?;
            continue;
        }
        if kind.is_fifo() {
            writeln!(text, "fifo {shown}")?;
            continue;
        }
        if kind.is_socket() {
            writeln!(text, "socket {shown}")?;
            continue;
        }
        writeln!(text, "{:o} {shown}", metadata.permissions().mode() & 0o7777)?;
        if texts && metadata.is_file() {
            text.push_str(&fs::read_to_string(&path)?);
        }
    }
    Ok(text)
}

/// Install writes pamird's settings from its options, and the relay's
/// drop-in where they allow low ports. Run again with no option but
/// `--no-start`, as at an upgrade, it keeps every setting, low ports among
/// them by the drop-in it finds, and names the commands in place of running
/// them. Run with low ports off, it removes the relay's drop-in, keeps the
/// drop-in's directory, and keeps the other settings. A settings file it
/// cannot read is refused before anything is written.
#[test]
fn install_keeps_the_settings() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    let mut first = Command::new(get_cargo_bin("pamir"));
    first.env("PATH", systemctl.path()?);
    first.args(["install", "--root"]).arg(root.path()).args([
        "--range",
        "172.31.0.0/16",
        "--uplinks",
        "eth0, wlan0",
        "--id-range",
        "3000041472-3000172543",
        "--low-ports",
        "yes",
    ]);
    assert_cmd_snapshot!(first, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    let etc = root.path().join("etc");
    let installed = tree(&etc, true)?;
    assert_snapshot!(installed, @r#"
    755 pamir
    644 pamir/pamird.conf
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 172.31.0.0/16
    uplinks = eth0, wlan0
    id_range = 3000041472-3000172543
    755 systemd
    755 systemd/system
    755 systemd/system/containerd.service.d
    644 systemd/system/containerd.service.d/pamir.conf
    # Written by `pamir install`: each pod's shim and its sandbox's threads run in
    # containerd's unit, tens to a pod.
    [Service]
    TasksMax=infinity
    755 systemd/system/pamir-relay.service.d
    644 systemd/system/pamir-relay.service.d/low-ports.conf
    # Written by `pamir install`, since this node allows low ports: the relay
    # may bind a published port below 1,024.
    [Service]
    AmbientCapabilities=CAP_NET_BIND_SERVICE
    CapabilityBoundingSet=CAP_NET_BIND_SERVICE
    755 sysusers.d
    644 sysusers.d/pamir.conf
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    "#);

    let mut again = Command::new(get_cargo_bin("pamir"));
    again.env("PATH", systemctl.path()?);
    again
        .args(["install", "--root"])
        .arg(root.path())
        .arg("--no-start");
    assert_cmd_snapshot!(again, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
    ");
    assert_eq!(tree(&etc, true)?, installed);

    let mut off = Command::new(get_cargo_bin("pamir"));
    off.env("PATH", systemctl.path()?);
    off.args(["install", "--root"])
        .arg(root.path())
        .args(["--low-ports", "no"]);
    assert_cmd_snapshot!(off, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    let left = tree(&etc, true)?;
    assert_snapshot!(left, @r#"
    755 pamir
    644 pamir/pamird.conf
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 172.31.0.0/16
    uplinks = eth0, wlan0
    id_range = 3000041472-3000172543
    755 systemd
    755 systemd/system
    755 systemd/system/containerd.service.d
    644 systemd/system/containerd.service.d/pamir.conf
    # Written by `pamir install`: each pod's shim and its sandbox's threads run in
    # containerd's unit, tens to a pod.
    [Service]
    TasksMax=infinity
    755 systemd/system/pamir-relay.service.d
    755 sysusers.d
    644 sysusers.d/pamir.conf
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    "#);

    fs::write(
        etc.join("pamir/pamird.conf"),
        "range = 172.31.0.0/16\nbogus = 1\n",
    )?;
    let before = tree(root.path(), true)?;
    let mut refused = Command::new(get_cargo_bin("pamir"));
    refused.env("PATH", systemctl.path()?);
    refused.args(["install", "--root"]).arg(root.path());
    // A temporary directory's name holds letters, digits, and dots, and a
    // dot matches itself among any character.
    let root_text = root.path().display().to_string();
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(refused, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/pamir/pamird.conf: line 2: `bogus` is not a setting: the settings are `range`, `uplinks`, and `id_range`
        Nothing was written.
        ");
    });
    assert_eq!(tree(root.path(), true)?, before);
    assert_snapshot!(systemctl.runs(root.path())?, @r#"
    systemd-sysusers --root [root] -
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    systemctl --root [root] enable pamird.service pamir-relay.service pamir-registry.service
    systemd-sysusers --root [root] -
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    systemctl --root [root] enable pamird.service pamir-relay.service pamir-registry.service
    "#);
    Ok(())
}

/// Under a root other than `/`, every path is resolved as if the root were
/// `/`, so no link leads out of it. An absolute link that names nothing
/// under the root is refused, and nothing is written, inside the root or
/// outside it, where the link's target lies on the machine. An absolute link
/// that names a directory under the root, as an image's own link does, is
/// followed there. A link at a file install writes is kept, and the file it
/// names replaced. A link planted at a file's temporary name is removed and
/// not followed. A file that already holds its contents is left as it is,
/// and one with the wrong mode is given its mode.
#[test]
fn install_stays_under_its_root() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    let outside = tempdir()?;
    symlink(outside.path(), root.path().join("etc"))?;
    let mut install = Command::new(get_cargo_bin("pamir"));
    install.env("PATH", systemctl.path()?);
    install.args(["install", "--root"]).arg(root.path());
    // A temporary directory's name holds letters, digits, and dots, and a
    // dot matches itself among any character.
    let root_text = root.path().display().to_string();
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(install, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/pamird.service: etc is a link that names nothing under the root
        Nothing was written.
        ");
    });
    let refused = format!(
        "under the root:\n{}outside it:\n{}",
        tree(root.path(), false)?,
        tree(outside.path(), false)?
    );

    fs::remove_file(root.path().join("etc"))?;
    for directory in ["data", "data/etc", "data/etc/pamir"] {
        fs::create_dir(root.path().join(directory))?;
        fs::set_permissions(root.path().join(directory), Permissions::from_mode(0o755))?;
    }
    symlink("/data/etc", root.path().join("etc"))?;
    fs::write(root.path().join("data/pamird.conf"), "")?;
    symlink(
        "/data/pamird.conf",
        root.path().join("data/etc/pamir/pamird.conf"),
    )?;
    symlink(
        outside.path().join("planted"),
        root.path().join("data/pamird.conf.new"),
    )?;
    let mut followed = Command::new(get_cargo_bin("pamir"));
    followed.env("PATH", systemctl.path()?);
    followed.args(["install", "--root"]).arg(root.path());
    assert_cmd_snapshot!(followed, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    let etc = root.path().join("data/etc");
    let sysusers = etc.join("sysusers.d/pamir.conf");
    let inode = fs::metadata(&sysusers)?.ino();
    fs::set_permissions(
        etc.join("systemd/system/containerd.service.d/pamir.conf"),
        Permissions::from_mode(0o600),
    )?;
    let mut again = Command::new(get_cargo_bin("pamir"));
    again.env("PATH", systemctl.path()?);
    again.args(["install", "--root"]).arg(root.path());
    assert_cmd_snapshot!(again, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    assert_snapshot!(
        format!(
            "{refused}\nfollowed, under the root:\n{}outside it:\n{}the sysusers file kept: {}",
            tree(root.path(), false)?,
            tree(outside.path(), false)?,
            fs::metadata(&sysusers)?.ino() == inode
        ),
        @"
    under the root:
    link etc
    outside it:

    followed, under the root:
    755 data
    755 data/etc
    755 data/etc/pamir
    link data/etc/pamir/pamird.conf
    755 data/etc/systemd
    755 data/etc/systemd/system
    755 data/etc/systemd/system/containerd.service.d
    644 data/etc/systemd/system/containerd.service.d/pamir.conf
    755 data/etc/sysusers.d
    644 data/etc/sysusers.d/pamir.conf
    644 data/pamird.conf
    link etc
    755 usr
    755 usr/local
    755 usr/local/lib
    755 usr/local/lib/systemd
    755 usr/local/lib/systemd/system
    644 usr/local/lib/systemd/system/pamir-registry.service
    644 usr/local/lib/systemd/system/pamir-relay.service
    644 usr/local/lib/systemd/system/pamird.service
    outside it:
    the sysusers file kept: true
    "
    );
    Ok(())
}

/// A file install would write that is not a file is refused before anything is
/// written. A link to `/dev/null` masks the file it stands for, as systemd
/// takes it, whether the link names it from the root or from the link's
/// directory, a directory reached through a link of its own among them, and
/// install leaves the machine's `/dev/null` alone. A unit of Pamir's masked
/// under `/etc` or `/run` is refused too, since its enabling would fail,
/// whether by a link that reaches `/dev/null` beyond a linked directory or by
/// an empty file. A file there that overrides a unit is reported, and a link
/// there to install's own unit is not. A file in the way of the directory
/// that holds install's units is refused, under the path of the unit it
/// would hold. A FIFO would block install's read of it,
/// and a socket or a directory would fail only after the files before it were
/// written. A directory at a file's temporary name would fail the same way, and
/// so is refused too, also for the relay's drop-in when low ports are turned
/// off and install removes it. The settings file is read before anything else,
/// and a FIFO there, or a file that is not UTF-8, is refused as well. Any other
/// file whose text is not UTF-8 is only replaced.
#[test]
fn install_writes_only_files() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    for directory in [
        "etc",
        "etc/pamir",
        "etc/sysusers.d",
        "etc/systemd",
        "etc/systemd/system",
        "etc/systemd/system/containerd.service.d",
    ] {
        fs::create_dir(root.path().join(directory))?;
        fs::set_permissions(root.path().join(directory), Permissions::from_mode(0o755))?;
    }
    let sysusers = root.path().join("etc/sysusers.d");
    let containerd = root.path().join("etc/systemd/system/containerd.service.d");
    let root_text = root.path().display().to_string();
    let mut trees = String::new();

    symlink("/dev/null", sysusers.join("pamir.conf"))?;
    let mut masked = Command::new(get_cargo_bin("pamir"));
    masked.env("PATH", systemctl.path()?);
    masked.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(masked, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/sysusers.d/pamir.conf: it is masked, a link to /dev/null, and Pamir needs it: remove the link and run install again
        Nothing was written.
        ");
    });
    writeln!(trees, "masked:\n{}", tree(root.path(), false)?)?;
    fs::remove_file(sysusers.join("pamir.conf"))?;

    symlink("../../dev/null", sysusers.join("pamir.conf"))?;
    let mut relative = Command::new(get_cargo_bin("pamir"));
    relative.env("PATH", systemctl.path()?);
    relative.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(relative, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/sysusers.d/pamir.conf: it is masked, a link to /dev/null, and Pamir needs it: remove the link and run install again
        Nothing was written.
        ");
    });
    fs::remove_file(sysusers.join("pamir.conf"))?;

    fs::create_dir(root.path().join("elsewhere"))?;
    fs::set_permissions(root.path().join("elsewhere"), Permissions::from_mode(0o755))?;
    symlink("/elsewhere", sysusers.join("linked"))?;
    symlink("../dev/null", root.path().join("elsewhere/pamir.conf"))?;
    symlink("linked/pamir.conf", sysusers.join("pamir.conf"))?;
    let mut through_a_link = Command::new(get_cargo_bin("pamir"));
    through_a_link.env("PATH", systemctl.path()?);
    through_a_link.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(through_a_link, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/sysusers.d/pamir.conf: it is masked, a link to /dev/null, and Pamir needs it: remove the link and run install again
        Nothing was written.
        ");
    });
    fs::remove_file(sysusers.join("pamir.conf"))?;
    fs::remove_file(sysusers.join("linked"))?;
    fs::remove_file(root.path().join("elsewhere/pamir.conf"))?;
    fs::remove_dir(root.path().join("elsewhere"))?;

    symlink(
        "/dev/null",
        root.path().join("etc/systemd/system/pamird.service"),
    )?;
    let mut masked_unit = Command::new(get_cargo_bin("pamir"));
    masked_unit.env("PATH", systemctl.path()?);
    masked_unit.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(masked_unit, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/pamird.service masks pamird.service: unmask it with `systemctl unmask pamird.service`
        Nothing was written.
        ");
    });
    fs::remove_file(root.path().join("etc/systemd/system/pamird.service"))?;

    fs::write(root.path().join("etc/systemd/system/pamird.service"), "")?;
    let mut empty_unit = Command::new(get_cargo_bin("pamir"));
    empty_unit.env("PATH", systemctl.path()?);
    empty_unit.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(empty_unit, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/pamird.service masks pamird.service: unmask it with `systemctl unmask pamird.service`
        Nothing was written.
        ");
    });
    fs::remove_file(root.path().join("etc/systemd/system/pamird.service"))?;

    fs::create_dir_all(root.path().join("dev/shm"))?;
    symlink("/dev/shm", root.path().join("etc/systemd/system/d"))?;
    symlink(
        "d/../null",
        root.path().join("etc/systemd/system/pamird.service"),
    )?;
    let mut beyond_a_link = Command::new(get_cargo_bin("pamir"));
    beyond_a_link.env("PATH", systemctl.path()?);
    beyond_a_link.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(beyond_a_link, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/pamird.service masks pamird.service: unmask it with `systemctl unmask pamird.service`
        Nothing was written.
        ");
    });
    fs::remove_file(root.path().join("etc/systemd/system/pamird.service"))?;
    fs::remove_file(root.path().join("etc/systemd/system/d"))?;
    fs::remove_dir_all(root.path().join("dev"))?;

    fs::create_dir_all(root.path().join("run/systemd/system"))?;
    symlink(
        "/dev/null",
        root.path().join("run/systemd/system/pamird.service"),
    )?;
    let mut masked_at_runtime = Command::new(get_cargo_bin("pamir"));
    masked_at_runtime.env("PATH", systemctl.path()?);
    masked_at_runtime
        .args(["install", "--root"])
        .arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(masked_at_runtime, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/run/systemd/system/pamird.service masks pamird.service: unmask it with `systemctl unmask --runtime pamird.service`
        Nothing was written.
        ");
    });
    fs::remove_dir_all(root.path().join("run"))?;

    fs::create_dir_all(root.path().join("usr/local"))?;
    fs::write(root.path().join("usr/local/lib"), "")?;
    let mut in_the_way = Command::new(get_cargo_bin("pamir"));
    in_the_way.env("PATH", systemctl.path()?);
    in_the_way.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(in_the_way, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/usr/local/lib/systemd/system/pamird.service: Not a directory (os error 20)
        Nothing was written.
        ");
    });
    fs::remove_dir_all(root.path().join("usr"))?;

    mknodat(
        CWD,
        containerd.join("pamir.conf"),
        FileType::Fifo,
        Mode::from_raw_mode(0o644),
        0,
    )?;
    let mut fifo = Command::new(get_cargo_bin("pamir"));
    fifo.env("PATH", systemctl.path()?);
    fifo.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(fifo, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/containerd.service.d/pamir.conf: it is a FIFO, not a file
        Nothing was written.
        ");
    });
    writeln!(trees, "a FIFO:\n{}", tree(root.path(), false)?)?;
    fs::remove_file(containerd.join("pamir.conf"))?;

    let listener = UnixListener::bind(containerd.join("pamir.conf"))?;
    let mut socket = Command::new(get_cargo_bin("pamir"));
    socket.env("PATH", systemctl.path()?);
    socket.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(socket, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/containerd.service.d/pamir.conf: it is a socket, not a file
        Nothing was written.
        ");
    });
    writeln!(trees, "a socket:\n{}", tree(root.path(), false)?)?;
    drop(listener);
    fs::remove_file(containerd.join("pamir.conf"))?;

    fs::create_dir(sysusers.join("pamir.conf"))?;
    fs::set_permissions(sysusers.join("pamir.conf"), Permissions::from_mode(0o755))?;
    let mut directory = Command::new(get_cargo_bin("pamir"));
    directory.env("PATH", systemctl.path()?);
    directory.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(directory, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/sysusers.d/pamir.conf: it is a directory, not a file
        Nothing was written.
        ");
    });
    writeln!(trees, "a directory:\n{}", tree(root.path(), false)?)?;
    fs::remove_dir(sysusers.join("pamir.conf"))?;

    fs::create_dir(sysusers.join("pamir.conf.new"))?;
    fs::set_permissions(
        sysusers.join("pamir.conf.new"),
        Permissions::from_mode(0o755),
    )?;
    let mut temporary = Command::new(get_cargo_bin("pamir"));
    temporary.env("PATH", systemctl.path()?);
    temporary.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(temporary, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/sysusers.d/pamir.conf: etc/sysusers.d/pamir.conf.new is a directory in the way of its temporary file
        Nothing was written.
        ");
    });
    writeln!(
        trees,
        "a directory at the temporary name:\n{}",
        tree(root.path(), false)?
    )?;
    fs::remove_dir(sysusers.join("pamir.conf.new"))?;

    mknodat(
        CWD,
        root.path().join("etc/pamir/pamird.conf"),
        FileType::Fifo,
        Mode::from_raw_mode(0o644),
        0,
    )?;
    let mut settings = Command::new(get_cargo_bin("pamir"));
    settings.env("PATH", systemctl.path()?);
    settings.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(settings, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/pamir/pamird.conf: it is not a file
        Nothing was written.
        ");
    });
    writeln!(
        trees,
        "a FIFO at the settings file:\n{}",
        tree(root.path(), false)?
    )?;
    fs::remove_file(root.path().join("etc/pamir/pamird.conf"))?;

    fs::write(
        root.path().join("etc/pamir/pamird.conf"),
        b"range = 10.250.0.0/16\xff\n",
    )?;
    let mut not_text = Command::new(get_cargo_bin("pamir"));
    not_text.env("PATH", systemctl.path()?);
    not_text.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(not_text, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/pamir/pamird.conf: it is not UTF-8
        Nothing was written.
        ");
    });
    fs::remove_file(root.path().join("etc/pamir/pamird.conf"))?;

    fs::write(containerd.join("pamir.conf"), b"\xff\xfe")?;
    fs::set_permissions(containerd.join("pamir.conf"), Permissions::from_mode(0o644))?;
    let mut replaced = Command::new(get_cargo_bin("pamir"));
    replaced.env("PATH", systemctl.path()?);
    replaced.args(["install", "--root"]).arg(root.path());
    assert_cmd_snapshot!(replaced, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    writeln!(
        trees,
        "containerd's drop-in replaced: {:?}",
        fs::read_to_string(containerd.join("pamir.conf"))?
            .lines()
            .last()
    )?;
    assert_snapshot!(trees, @r#"
    masked:
    755 etc
    755 etc/pamir
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    755 etc/sysusers.d
    link etc/sysusers.d/pamir.conf

    a FIFO:
    755 etc
    755 etc/pamir
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    fifo etc/systemd/system/containerd.service.d/pamir.conf
    755 etc/sysusers.d

    a socket:
    755 etc
    755 etc/pamir
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    socket etc/systemd/system/containerd.service.d/pamir.conf
    755 etc/sysusers.d

    a directory:
    755 etc
    755 etc/pamir
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    755 etc/sysusers.d
    755 etc/sysusers.d/pamir.conf

    a directory at the temporary name:
    755 etc
    755 etc/pamir
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    755 etc/sysusers.d
    755 etc/sysusers.d/pamir.conf.new

    a FIFO at the settings file:
    755 etc
    755 etc/pamir
    fifo etc/pamir/pamird.conf
    755 etc/systemd
    755 etc/systemd/system
    755 etc/systemd/system/containerd.service.d
    755 etc/sysusers.d

    containerd's drop-in replaced: Some("TasksMax=infinity")
    "#);

    let mut low_ports = Command::new(get_cargo_bin("pamir"));
    low_ports.env("PATH", systemctl.path()?);
    low_ports
        .args(["install", "--root"])
        .arg(root.path())
        .args(["--low-ports", "yes"]);
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(low_ports, @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
        ");
    });
    let drop_in = root.path().join("etc/systemd/system/pamir-relay.service.d");
    fs::create_dir(drop_in.join("low-ports.conf.new"))?;
    let before = tree(root.path(), true)?;
    let mut off = Command::new(get_cargo_bin("pamir"));
    off.env("PATH", systemctl.path()?);
    off.args(["install", "--root"])
        .arg(root.path())
        .args(["--low-ports", "no"]);
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(off, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/systemd/system/pamir-relay.service.d/low-ports.conf: etc/systemd/system/pamir-relay.service.d/low-ports.conf.new is a directory in the way of its temporary file
        Nothing was written.
        ");
    });
    assert_eq!(tree(root.path(), true)?, before);

    fs::remove_dir(drop_in.join("low-ports.conf.new"))?;
    fs::write(
        root.path()
            .join("etc/systemd/system/pamir-registry.service"),
        "[Service]\nExecStart=/bin/true\n",
    )?;
    let mut overridden = Command::new(get_cargo_bin("pamir"));
    overridden.env("PATH", systemctl.path()?);
    overridden.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(overridden, @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        note: [root]/etc/systemd/system/pamir-registry.service overrides the pamir-registry.service that install writes, and systemd runs it in its place
        Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
        ");
    });

    fs::remove_file(
        root.path()
            .join("etc/systemd/system/pamir-registry.service"),
    )?;
    symlink(
        "/usr/local/lib/systemd/system/pamir-registry.service",
        root.path()
            .join("etc/systemd/system/pamir-registry.service"),
    )?;
    let mut linked = Command::new(get_cargo_bin("pamir"));
    linked.env("PATH", systemctl.path()?);
    linked.args(["install", "--root"]).arg(root.path());
    assert_cmd_snapshot!(linked, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    Ok(())
}

/// A link whose text climbs out of a linked directory, with `..`, names
/// what the kernel finds there: install writes pamird's settings to the file
/// it read them from, and makes no file where the text alone would lead. A
/// link that climbs out of a directory that is not there names nothing, and
/// is refused. A link that climbs only out of directories that are there, to
/// a directory that is not, names a file there, and install makes the
/// directory. Install follows eight links one after another, and refuses a
/// ninth.
#[test]
fn install_writes_where_a_link_leads() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    for directory in ["etc", "etc/pamir", "srv", "srv/a", "srv/a/b"] {
        fs::create_dir(root.path().join(directory))?;
        fs::set_permissions(root.path().join(directory), Permissions::from_mode(0o755))?;
    }
    symlink("/srv/a/b", root.path().join("etc/pamir/d"))?;
    symlink("d/../real.conf", root.path().join("etc/pamir/pamird.conf"))?;
    fs::write(
        root.path().join("srv/a/real.conf"),
        "range = 172.31.0.0/16\n",
    )?;
    let mut install = Command::new(get_cargo_bin("pamir"));
    install.env("PATH", systemctl.path()?);
    install
        .args(["install", "--root"])
        .arg(root.path())
        .args(["--uplinks", "eth9", "--no-start"]);
    assert_cmd_snapshot!(install, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
    ");
    assert_snapshot!(
        format!(
            "{}made where the text alone leads: {}",
            fs::read_to_string(root.path().join("srv/a/real.conf"))?,
            root.path().join("etc/pamir/real.conf").exists()
        ),
        @"
    # pamird's settings for this node. `pamir install` writes them and keeps
    # them during every upgrade. pamird reads them when it starts.
    range = 172.31.0.0/16
    uplinks = eth9
    id_range = 2113929216-2130706431
    made where the text alone leads: false
    "
    );
    fs::remove_file(root.path().join("etc/pamir/pamird.conf"))?;
    symlink("x/../real.conf", root.path().join("etc/pamir/pamird.conf"))?;
    let mut missing = Command::new(get_cargo_bin("pamir"));
    missing.env("PATH", systemctl.path()?);
    missing.args(["install", "--root"]).arg(root.path());
    let root_text = root.path().display().to_string();
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(missing, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/pamir/pamird.conf: etc/pamir/x/../real.conf climbs out of a directory that is not there, and names nothing
        Nothing was written.
        ");
    });

    fs::remove_file(root.path().join("etc/pamir/pamird.conf"))?;
    symlink(
        "../../data/pamird.conf",
        root.path().join("etc/pamir/pamird.conf"),
    )?;
    let mut climbs_first = Command::new(get_cargo_bin("pamir"));
    climbs_first.env("PATH", systemctl.path()?);
    climbs_first
        .args(["install", "--root"])
        .arg(root.path())
        .args(["--uplinks", "eth9", "--no-start"]);
    assert_cmd_snapshot!(climbs_first, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
    ");
    assert_snapshot!(
        format!(
            "data/pamird.conf made: {}",
            root.path().join("data/pamird.conf").is_file()
        ),
        @"data/pamird.conf made: true"
    );

    fs::remove_file(root.path().join("etc/pamir/pamird.conf"))?;
    symlink("l2", root.path().join("etc/pamir/pamird.conf"))?;
    for link in 2..8 {
        symlink(
            format!("l{}", link + 1),
            root.path().join(format!("etc/pamir/l{link}")),
        )?;
    }
    symlink("/srv/a/real.conf", root.path().join("etc/pamir/l8"))?;
    let mut eight = Command::new(get_cargo_bin("pamir"));
    eight.env("PATH", systemctl.path()?);
    eight
        .args(["install", "--root"])
        .arg(root.path())
        .args(["--no-start"]);
    assert_cmd_snapshot!(eight, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
    ");
    fs::remove_file(root.path().join("etc/pamir/l8"))?;
    symlink("l9", root.path().join("etc/pamir/l8"))?;
    symlink("/srv/a/real.conf", root.path().join("etc/pamir/l9"))?;
    let mut nine = Command::new(get_cargo_bin("pamir"));
    nine.env("PATH", systemctl.path()?);
    nine.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(nine, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: [root]/etc/pamir/pamird.conf: Too many levels of symbolic links (os error 40)
        Nothing was written.
        ");
    });
    Ok(())
}

/// A run whose `systemd-sysusers` fails, and one whose `systemctl` fails,
/// have written the files, and say so, with the commands that finish the
/// work. The next run makes the user and enables the units, though it writes
/// nothing new.
#[test]
fn install_finishes_after_a_failure() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let failing_sysusers = FakeSystemd::failing_sysusers()?;
    let mut no_users = Command::new(get_cargo_bin("pamir"));
    no_users.env("PATH", failing_sysusers.path()?);
    no_users.args(["install", "--root"]).arg(root.path());
    let root_text = root.path().display().to_string();
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(no_users, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: `systemd-sysusers --root [root] -` failed: Failed to take /etc/passwd lock: Permission denied
        The files are written. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
        ");
    });
    let failing = FakeSystemd::failing()?;
    let mut failed = Command::new(get_cargo_bin("pamir"));
    failed.env("PATH", failing.path()?);
    failed.args(["install", "--root"]).arg(root.path());
    with_settings!({filters => vec![(root_text.as_str(), "[root]")]}, {
        assert_cmd_snapshot!(failed, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
        error: `systemctl --root [root] enable pamird.service pamir-relay.service pamir-registry.service` failed: Failed to enable unit: Read-only file system
        The files are written. To start Pamir at the image's first boot, run these in the image: `systemd-sysusers /etc/sysusers.d/pamir.conf`, then `systemctl enable pamird.service pamir-relay.service pamir-registry.service`.
        ");
    });
    let written = tree(root.path(), false)?;
    let systemctl = FakeSystemd::new()?;
    let mut fixed = Command::new(get_cargo_bin("pamir"));
    fixed.env("PATH", systemctl.path()?);
    fixed.args(["install", "--root"]).arg(root.path());
    assert_cmd_snapshot!(fixed, @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    ");
    assert_eq!(tree(root.path(), false)?, written);
    assert_snapshot!(systemctl.runs(root.path())?, @r#"
    systemd-sysusers --root [root] -
    # Written by `pamir install`: the relay's user, and its group of the same name.
    u pamir-relay - "Pamir relay" / /usr/sbin/nologin
    systemctl --root [root] enable pamird.service pamir-relay.service pamir-registry.service
    "#);
    Ok(())
}

/// A second run under one root waits for the first to end, and says so.
#[test]
fn install_waits_for_another_run() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let systemctl = FakeSystemd::new()?;
    let held = File::open(root.path())?;
    flock(&held, FlockOperation::LockExclusive)?;
    let mut waiting = Command::new(get_cargo_bin("pamir"))
        .env("PATH", systemctl.path()?)
        .args(["install", "--root"])
        .arg(root.path())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut said = BufReader::new(waiting.stderr.take().ok_or("no standard error")?);
    let mut first = String::new();
    said.read_line(&mut first)?;
    drop(held);
    let mut rest = String::new();
    said.read_to_string(&mut rest)?;
    let status = waiting.wait()?;
    assert_snapshot!(
        format!("{first}{rest}success: {}", status.success())
            .replace(&root.path().display().to_string(), "[root]"),
        @"
    Waiting for another run of install under [root] to end.
    Installed. Made the relay's user, and enabled the units, to start at the image's first boot.
    success: true
    "
    );
    Ok(())
}
