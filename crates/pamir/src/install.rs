//! `pamir install` sets a host up to run Pamir. It writes the units of the
//! three services. The units are compiled into the program, so that the program
//! is all a release ships. Beside them it writes the node's own settings, the
//! relay's user, and systemd drop-in files for containerd and the relay. Then
//! it has systemd take what it wrote: it reloads the units, restarts each
//! running service due a restart, and enables and starts the units. It runs
//! again during every upgrade, keeping the settings it finds.
//!
//! The units name the program as `/usr/local/bin/pamir`, so under `/` install
//! refuses to run from anywhere else.
//!
//! `docs/reference/installer.md` describes what install checks, writes, and
//! has systemd do.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            ffi::OsStringExt,
            fs::{MetadataExt, PermissionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

use pamir_netwall::{
    Decision, Facts, Family, NETWALL_PIN, NetlinkError, Program, Requested, SETTINGS_PATH, Service,
    ServicePlan, Settings, Shown, Socket, count_pod_veths, decide, drop_chains, in_namespace,
    listed_ids, pamir0, plan_commands, plan_services, primary_gids, read_device, read_host,
    subordinate_ids, units_shown,
};
use pamir_state_files::RELAY_USER;
use rustix::{
    fs::{
        AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, ResolveFlags, Stat, fchmod, flock,
        fstat, mkdirat, open, openat, openat2, readlinkat, renameat, statat, unlinkat,
    },
    io::Errno,
    process::geteuid,
};

/// Where systemd looks for the units of what is installed under
/// `/usr/local`, from the root of the host's files.
const UNIT_DIRECTORY: &str = "usr/local/lib/systemd/system";

/// The registry's unit.
const REGISTRY_UNIT: &str = include_str!("../../../systemd/pamir-registry.service");

/// The relay's unit.
const RELAY_UNIT: &str = include_str!("../../../systemd/pamir-relay.service");

/// pamird's unit.
const PAMIRD_UNIT: &str = include_str!("../../../systemd/pamird.service");

/// The directory of the relay's drop-ins. Install keeps it once made, so
/// that its change time records a drop-in made or removed.
const RELAY_DROP_INS: &str = "etc/systemd/system/pamir-relay.service.d";

/// The relay's drop-in where the relay may bind a low port. A drop-in under
/// `/etc` holds a host's own settings, so the unit Pamir ships stays the same
/// on every host. The drop-in is there exactly where the relay may, so it is
/// the setting's record.
const LOW_PORTS: (&str, &str) = (
    "etc/systemd/system/pamir-relay.service.d/low-ports.conf",
    "# Written by `pamir install`, since this node allows low ports: the relay\n\
     # may bind a published port below 1,024.\n\
     [Service]\n\
     AmbientCapabilities=CAP_NET_BIND_SERVICE\n\
     CapabilityBoundingSet=CAP_NET_BIND_SERVICE\n",
);

/// Where the relay's user and group are, for systemd to make.
const SYSUSERS: &str = "etc/sysusers.d/pamir.conf";

/// The directories systemd looks in for a system unit's programs, where
/// pamird finds `nft`.
const UNIT_PATH: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// The program, at the path the units name.
const PROGRAM: &str = "/usr/local/bin/pamir";

/// The directory systemd makes when it boots the machine, by which a
/// program tells that systemd runs.
const SYSTEMD_RUNNING: &str = "/run/systemd/system";

/// How many links install follows at the end of a path, one after another.
const LINKS_FOLLOWED: usize = 8;

/// containerd's drop-in. A pod's containerd shim and its sandbox's threads
/// run in containerd's unit, tens to a pod, so its tasks have no cap, as
/// Docker's daemon has none. A distribution owns containerd's unit, and a
/// drop-in leaves it as it shipped.
const CONTAINERD: (&str, &str) = (
    "etc/systemd/system/containerd.service.d/pamir.conf",
    "# Written by `pamir install`: each pod's shim and its sandbox's threads run in\n\
     # containerd's unit, tens to a pod.\n\
     [Service]\n\
     TasksMax=infinity\n",
);

/// Runs `pamir install` for the host whose files are under `root`. With the
/// root `/` it reads the machine it runs on first. Under another root it
/// reads nothing from the machine, and skips its checks of the host: that
/// root is a host's image, or a test's directory. Two runs under one root take
/// turns: each holds a lock on the root from its first read to its last
/// write. Where `start` is true, install has systemd take what it wrote:
/// under `/` it reloads the units, restarts each running service due a
/// restart, and enables and starts the units. Under another root it enables
/// the units. Where `start` is false, it names the commands instead.
#[expect(clippy::print_stderr, reason = "a command reports to its terminal")]
pub(crate) fn run(root: &Path, requested: &Requested, start: bool) -> ExitCode {
    // A root such as `/usr/..` or a link to `/` is the machine's own root.
    let root = match fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("error: {}: {error}", root.display());
            return ExitCode::FAILURE;
        }
    };
    let root = root.as_path();
    let root_directory = match open_root(root) {
        Ok(opened) => opened,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let locked = match flock(&root_directory, FlockOperation::NonBlockingLockExclusive) {
        Err(Errno::WOULDBLOCK) => {
            eprintln!(
                "Waiting for another run of install under {} to end.",
                root.display()
            );
            flock(&root_directory, FlockOperation::LockExclusive)
        }
        other => other,
    };
    if let Err(error) = locked {
        eprintln!("error: locking {}: {error}", root.display());
        return ExitCode::FAILURE;
    }
    let decision = match decision(root, &root_directory, requested) {
        Ok(decision) => decision,
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!("Nothing was written.");
            return ExitCode::FAILURE;
        }
    };
    for report in &decision.reports {
        eprintln!("note: {report}");
    }
    if !decision.refusals.is_empty() {
        for refusal in &decision.refusals {
            eprintln!("error: {refusal}");
        }
        eprintln!("Nothing was written.");
        return ExitCode::FAILURE;
    }
    let mut changed = false;
    if let Err(error) = install(root, &root_directory, &decision, &mut changed) {
        eprintln!("error: {error}");
        if changed {
            eprintln!("Fix the error, and run install again to finish.");
        } else {
            eprintln!("Nothing was written.");
        }
        return ExitCode::FAILURE;
    }
    if root != Path::new("/") {
        return start_in_image(root, start);
    }
    let systemd = Path::new(SYSTEMD_RUNNING).is_dir();
    if start && !systemd {
        eprintln!("note: systemd is not running, so install starts nothing");
    }
    if !start || !systemd {
        let plan = plan_services(&Shown::UNASKED, [None; 3]);
        eprintln!("Installed. {}", plan_commands(&plan));
        return ExitCode::SUCCESS;
    }
    let shown = match show_units() {
        Ok(shown) => shown,
        Err(error) => {
            eprintln!("error: {error}");
            let plan = plan_services(&Shown::UNASKED, [None; 3]);
            eprintln!("The files are written. {}", plan_commands(&plan));
            return ExitCode::FAILURE;
        }
    };
    let plan = plan_services(&shown, Service::ALL.map(changed_at));
    match carry_out(&plan) {
        Ok(done) => {
            eprintln!("Installed. {done}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!("The files are written. {}", plan_commands(&plan));
            ExitCode::FAILURE
        }
    }
}

/// Makes the relay's user in a host's image under `root`, and enables the
/// units, for the image's first boot. Neither needs a running systemd. The
/// user is made now, since systemd makes users at boot only where `/usr` is
/// newer than the image's last update. Where `start` is false, it names the
/// commands instead.
#[expect(clippy::print_stderr, reason = "a command reports to its terminal")]
fn start_in_image(root: &Path, start: bool) -> ExitCode {
    let units = Service::ALL.map(Service::unit);
    let commands = format!(
        "To start Pamir at the image's first boot, run these in the image: `systemd-sysusers \
         /{SYSUSERS}`, then `systemctl enable {}`.",
        units.join(" ")
    );
    if !start {
        eprintln!("Installed. {commands}");
        return ExitCode::SUCCESS;
    }
    let mut arguments = vec![
        OsString::from("--root"),
        root.as_os_str().to_owned(),
        "enable".into(),
    ];
    arguments.extend(units.map(OsString::from));
    match make_users(root).and_then(|()| tool("systemctl", &arguments, "")) {
        Ok(_) => {
            eprintln!(
                "Installed. Made the relay's user, and enabled the units, to start at the \
                 image's first boot."
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!("The files are written. {commands}");
            ExitCode::FAILURE
        }
    }
}

/// Asks systemd, before install acts, of the three services and containerd:
/// whether each service runs and since when, and whether systemd holds a
/// stale copy of each unit. Times are asked for in UTC to the microsecond,
/// so that they read the same whatever the machine's zone, and a start in the
/// same second as a change is told from it.
fn show_units() -> Result<Shown, String> {
    let mut arguments = vec![
        OsString::from("show"),
        "--property=MainPID,NeedDaemonReload,LoadState,ExecMainStartTimestamp".into(),
        "--timestamp=us+utc".into(),
    ];
    arguments.extend(Service::ALL.map(|service| OsString::from(service.unit())));
    arguments.push("containerd.service".into());
    Ok(units_shown(&tool("systemctl", &arguments, "")?))
}

/// The microsecond at which a file `service` reads last changed, by the files'
/// change times: the program, the service's unit, and pamird's settings or
/// the relay's drop-ins. A change time is set whenever a file is made or
/// changed, and no program can set it back. A link counts by its own change
/// time too, so a link repointed at an older file, as at a rollback, counts
/// as a change.
fn changed_at(service: Service) -> Option<i64> {
    let unit = Path::new(UNIT_DIRECTORY).join(service.unit());
    let (low_ports, _) = LOW_PORTS;
    let read: Vec<PathBuf> = match service {
        Service::Pamird => vec![unit, PathBuf::from(SETTINGS_PATH)],
        Service::Relay => vec![
            unit,
            PathBuf::from(RELAY_DROP_INS),
            PathBuf::from(low_ports),
        ],
        Service::Registry => vec![unit],
    };
    read.iter()
        .map(|path| Path::new("/").join(path))
        .chain([PathBuf::from(PROGRAM)])
        .flat_map(|path| [fs::symlink_metadata(&path), fs::metadata(&path)])
        .filter_map(Result::ok)
        .map(|metadata| metadata.ctime() * 1_000_000 + metadata.ctime_nsec() / 1_000)
        .max()
}

/// Whether two files' metadata are of one file.
fn same_file(one: &fs::Metadata, other: &fs::Metadata) -> bool {
    (one.dev(), one.ino()) == (other.dev(), other.ino())
}

/// Has systemd make the relay's user, carry `plan` out, and then enable and
/// start the units, and says what it did. A restart comes before the start,
/// so that a service the start begins is not restarted at once.
fn carry_out(plan: &ServicePlan) -> Result<String, String> {
    make_users(Path::new("/"))?;
    let mut done = vec!["Made the relay's user.".to_owned()];
    if plan.reload {
        tool("systemctl", &["daemon-reload".into()], "")?;
        done.push("Reloaded systemd's units.".to_owned());
    }
    if !plan.restart.is_empty() {
        let mut arguments = vec![OsString::from("try-restart")];
        arguments.extend(
            plan.restart
                .iter()
                .map(|service| OsString::from(service.unit())),
        );
        tool("systemctl", &arguments, "")?;
        let restarted: Vec<&str> = plan.restart.iter().map(|service| service.unit()).collect();
        done.push(format!("Restarted {}.", restarted.join(" ")));
    }
    let mut arguments = vec![OsString::from("enable"), "--now".into()];
    arguments.extend(Service::ALL.map(|service| OsString::from(service.unit())));
    tool("systemctl", &arguments, "")?;
    done.push("pamird, pamir-relay, and pamir-registry are enabled and running.".to_owned());
    Ok(done.join(" "))
}

/// The relay's user and its group, as the file under `/etc/sysusers.d`
/// holds them.
fn users() -> String {
    format!(
        "# Written by `pamir install`: the relay's user, and its group of the same name.\n\
         u {RELAY_USER} - \"Pamir relay\" / /usr/sbin/nologin\n"
    )
}

/// Has systemd make the relay's user under `root`, as a package does when it
/// is installed. The users are given on standard input, since
/// `systemd-sysusers --root` reads a file it is named outside the root.
/// Under another root than `/`, it writes the image's own files.
fn make_users(root: &Path) -> Result<(), String> {
    let mut arguments = Vec::new();
    if root != Path::new("/") {
        arguments.extend([OsString::from("--root"), root.as_os_str().to_owned()]);
    }
    arguments.push("-".into());
    tool("systemd-sysusers", &arguments, &users()).map(|_| ())
}

/// Runs `program` from the path with `arguments` and `input` on its
/// standard input, and returns what it printed.
fn tool(program: &str, arguments: &[OsString], input: &str) -> Result<String, String> {
    let shown = arguments
        .iter()
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let failed = |error: io::Error| format!("`{program} {shown}`: {error}");
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    // A program that ends without reading its input closes the pipe first.
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(input.as_bytes())
        && error.kind() != ErrorKind::BrokenPipe
    {
        let _ended = child.wait();
        return Err(failed(error));
    }
    let output = child.wait_with_output().map_err(failed)?;
    if !output.status.success() {
        return Err(format!(
            "`{program} {shown}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads pamird's settings file and, under the root `/`, the host, and
/// decides. It also looks for the relay's drop-in for low ports, and for a
/// unit of Pamir's under `/etc` or `/run` that masks or overrides the unit
/// install writes. Every path is read under `root` as every file install
/// writes is, so a link in a host's image names a file of the image.
fn decision(
    root: &Path,
    root_directory: &OwnedFd,
    requested: &Requested,
) -> Result<Decision, String> {
    let shown = root.join(SETTINGS_PATH);
    let fail = |error: io::Error| format!("{}: {error}", shown.display());
    let file = match open_in_root(
        root_directory,
        Path::new(SETTINGS_PATH),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
    ) {
        Ok(opened) => {
            let (bytes, _) = read_file(opened).map_err(fail)?;
            let text =
                String::from_utf8(bytes).map_err(|_| fail(io::Error::other("it is not UTF-8")))?;
            Some(
                text.parse::<Settings>()
                    .map_err(|error| format!("{}: {error}", shown.display()))?,
            )
        }
        Err(Errno::NOENT) => None,
        Err(error) => return Err(fail(error.into())),
    };
    let facts = if root == Path::new("/") {
        read_facts()?
    } else {
        Facts::default()
    };
    let (low_ports, _) = LOW_PORTS;
    let low_ports_found = found(root_directory, Path::new(low_ports))
        .map_err(|error| format!("{}: {error}", root.join(low_ports).display()))?;
    let mut decision = decide(&facts, file.as_ref(), low_ports_found, requested);
    for unit in Service::ALL.map(Service::unit) {
        let own = Path::new(UNIT_DIRECTORY).join(unit);
        let own = target(root_directory, &own)
            .map_err(|error| format!("{}: {error}", root.join(&own).display()))?;
        for directory in ["etc/systemd/system", "run/systemd/system"] {
            let path = Path::new(directory).join(unit);
            let shown = root.join(&path);
            let at = |error: io::Error| format!("{}: {error}", shown.display());
            let named = target(root_directory, &path).map_err(at)?;
            if masks(root_directory, &named, true).map_err(at)? {
                // `systemctl unmask` acts on `/etc` alone, unless told
                // otherwise.
                let runtime = if directory.starts_with("run/") {
                    " --runtime"
                } else {
                    ""
                };
                decision.refusals.push(format!(
                    "{} masks {unit}: unmask it with `systemctl unmask{runtime} {unit}`",
                    shown.display()
                ));
            } else if named != own && found(root_directory, &named).map_err(at)? {
                decision.reports.push(format!(
                    "{} overrides the {unit} that install writes, and systemd runs it in its \
                     place",
                    shown.display()
                ));
            }
        }
    }
    Ok(decision)
}

/// Whether the file at `path` under `root` masks what it stands for, as
/// systemd takes it: `/dev/null` by its path, any character device, or,
/// where `empty_masks`, as for a unit, an empty file.
fn masks(root: &OwnedFd, path: &Path, empty_masks: bool) -> io::Result<bool> {
    if path == Path::new("dev/null") {
        return Ok(true);
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(false);
    };
    let Some(holding) = directory(root, parent, Walk::Find)? else {
        return Ok(false);
    };
    let stat = match statat(&holding, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(match FileType::from_raw_mode(stat.st_mode) {
        FileType::CharacterDevice => true,
        FileType::RegularFile => empty_masks && stat.st_size == 0,
        FileType::Directory
        | FileType::Symlink
        | FileType::Fifo
        | FileType::Socket
        | FileType::BlockDevice
        | FileType::Unknown => false,
    })
}

/// Whether anything, a link included, is at `path` under `root`.
fn found(root: &OwnedFd, path: &Path) -> io::Result<bool> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Errno::INVAL.into());
    };
    let Some(holding) = directory(root, parent, Walk::Find)? else {
        return Ok(false);
    };
    match statat(&holding, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Reads the facts behind install's decision: the host's addresses, routes, and
/// devices, whose `pamir0` there is, the pods' veths in the netwall, the ids
/// of the host's accounts, groups, and subordinate ranges, the forward chains
/// of other programs, whether `nft` is there, and whether this program is
/// `/usr/local/bin/pamir`.
fn read_facts() -> Result<Facts, String> {
    let netlink = |error: NetlinkError| format!("reading the host: {error}");
    let mut socket = Socket::open(Family::Route, 0).map_err(|error| error.to_string())?;
    let host = read_host(&mut socket).map_err(netlink)?.state;
    let host_pamir0 = read_device(&mut socket, "pamir0").map_err(netlink)?;
    // An empty file at the pin is what a start that failed before binding
    // leaves, and holds no namespace: the kernel refuses to join it.
    // A FIFO at the pin, opened without blocking, cannot hang install.
    let pin = open(
        NETWALL_PIN,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    );
    let (netwall_up, pod_veths) = match pin {
        Ok(pin) => match in_namespace(pin.as_fd(), || -> Result<_, String> {
            let mut socket = Socket::open(Family::Route, 0).map_err(|error| error.to_string())?;
            Ok((
                read_device(&mut socket, "up").map_err(netlink)?,
                count_pod_veths(&mut socket).map_err(netlink)?,
            ))
        }) {
            Ok(read) => read?,
            // The kernel answers a join of a file that is no namespace with
            // EINVAL. The standard library calls EINVAL invalid input.
            Err(error) if error.kind() == ErrorKind::InvalidInput => (None, 0),
            Err(error) => return Err(format!("{NETWALL_PIN}: {error}")),
        },
        Err(Errno::NOENT) => (None, 0),
        Err(error) => return Err(format!("{NETWALL_PIN}: {error}")),
    };
    let nft = find_nft();
    let (chains, chains_unread) = match &nft {
        Some(nft) => match Command::new(nft).args(["list", "chains"]).output() {
            Ok(output) if output.status.success() => {
                (drop_chains(&String::from_utf8_lossy(&output.stdout)), None)
            }
            Ok(output) => (
                Vec::new(),
                Some(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
            ),
            Err(error) => (Vec::new(), Some(error.to_string())),
        },
        None => (Vec::new(), None),
    };
    let passwd = host_file("/etc/passwd")?;
    let program = match fs::metadata(PROGRAM) {
        Err(_) => Program::Missing,
        Ok(installed) => match fs::metadata("/proc/self/exe") {
            Ok(this) if same_file(&this, &installed) => Program::This,
            Ok(_) | Err(_) => Program::Other,
        },
    };
    Ok(Facts {
        host,
        pamir0: pamir0(host_pamir0, netwall_up),
        pod_veths,
        uids: listed_ids(&passwd),
        gids: [listed_ids(&host_file("/etc/group")?), primary_gids(&passwd)].concat(),
        subordinate_uids: subordinate_ids(&host_file("/etc/subuid")?),
        subordinate_gids: subordinate_ids(&host_file("/etc/subgid")?),
        drop_chains: chains,
        chains_unread,
        nft: nft.is_some(),
        program,
        read: true,
    })
}

/// The text of the machine's file at `path`, or none where it is missing.
fn host_file(path: &str) -> Result<String, String> {
    let fail = |error: io::Error| format!("{path}: {error}");
    let opened = match open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => opened,
        Err(Errno::NOENT) => return Ok(String::new()),
        Err(error) => return Err(fail(error.into())),
    };
    let (bytes, _) = read_file(opened).map_err(fail)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// `nft` where pamird's unit finds it: an executable file in a directory of
/// systemd's path for system units, whatever the path of install's caller.
fn find_nft() -> Option<PathBuf> {
    UNIT_PATH
        .iter()
        .map(|directory| Path::new(directory).join("nft"))
        .find(|path| {
            fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

/// Writes every file under `root` for `decision`, and sets `changed` once
/// it changes one. Every path is checked before the first write, so a path
/// that leads nowhere under `root`, or names what is not a file, leaves
/// nothing written.
fn install(
    root: &Path,
    root_directory: &OwnedFd,
    decision: &Decision,
    changed: &mut bool,
) -> Result<(), String> {
    let (low_ports, low_ports_contents) = LOW_PORTS;
    let (containerd, containerd_contents) = CONTAINERD;
    let planned: Vec<(PathBuf, Option<String>)> = vec![
        (
            Path::new(UNIT_DIRECTORY).join("pamir-registry.service"),
            Some(REGISTRY_UNIT.to_owned()),
        ),
        (
            Path::new(UNIT_DIRECTORY).join("pamir-relay.service"),
            Some(RELAY_UNIT.to_owned()),
        ),
        (
            Path::new(UNIT_DIRECTORY).join("pamird.service"),
            Some(PAMIRD_UNIT.to_owned()),
        ),
        (
            PathBuf::from(low_ports),
            decision.low_ports.then(|| low_ports_contents.to_owned()),
        ),
        (
            PathBuf::from(containerd),
            Some(containerd_contents.to_owned()),
        ),
        (PathBuf::from(SYSUSERS), Some(users())),
        (
            PathBuf::from(SETTINGS_PATH),
            Some(decision.settings.to_text()),
        ),
    ];
    for (path, contents) in &planned {
        check(root_directory, path, contents.is_some())
            .map_err(|error| format!("{}: {error}", root.join(path).display()))?;
    }
    for (path, contents) in &planned {
        *changed |= match contents {
            Some(contents) => write(root, root_directory, path, contents)?,
            None => remove(root, root_directory, path)?,
        };
    }
    Ok(())
}

/// Opens `root`. Install resolves every path it reads and writes under
/// `root`.
fn open_root(root: &Path) -> Result<OwnedFd, String> {
    open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("{}: {error}", root.display()))
}

/// How [`directory`] takes a directory that is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Walk {
    /// A missing directory, or a link that names nothing, is none: there is
    /// nothing under it to remove.
    Find,
    /// A missing directory is none, and a link that names nothing is
    /// refused, since a write would make the directory where the link
    /// stands.
    Check,
    /// A missing directory is made, and a link that names nothing is
    /// refused.
    Make,
}

/// How many times [`open_in_root`] tries an open the kernel refuses with
/// `EAGAIN`. A race lasts as long as one rename or mount, so a few tries are
/// enough, and the bound keeps a host that renames without pause from holding
/// install forever.
const OPEN_TRIES: usize = 64;

/// Opens `path` under `root`, resolved as if `root` were `/`. The kernel
/// refuses such an open with `EAGAIN` where a rename or a mount anywhere on the
/// host raced a `..` in the path, since it cannot then be sure that the `..`
/// stayed under the root. Such an open is tried again, up to [`OPEN_TRIES`]
/// times.
fn open_in_root(root: &OwnedFd, path: &Path, flags: OFlags) -> Result<OwnedFd, Errno> {
    let mut tries = 1;
    loop {
        match openat2(root, path, flags, Mode::empty(), ResolveFlags::IN_ROOT) {
            Err(Errno::AGAIN) if tries < OPEN_TRIES => tries += 1,
            opened => return opened,
        }
    }
}

/// Opens the directory `path` under `root`, resolved as if `root` were `/`,
/// so that no link and no `..` leads out of it however the path changes
/// meanwhile. A directory made is given the mode `0755`, whatever the umask.
fn directory(root: &OwnedFd, path: &Path, walk: Walk) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut walked = PathBuf::new();
    let mut opened = open_in_root(root, Path::new("."), flags)?;
    for component in path {
        walked.push(component);
        opened = match open_in_root(root, &walked, flags) {
            Ok(next) => next,
            Err(Errno::NOENT)
                if walk != Walk::Find
                    && statat(&opened, component, AtFlags::SYMLINK_NOFOLLOW).is_ok() =>
            {
                return Err(io::Error::other(format!(
                    "{} is a link that names nothing under the root",
                    walked.display()
                )));
            }
            Err(Errno::NOENT) if walk == Walk::Make => {
                mkdirat(&opened, component, Mode::from_raw_mode(0o755))?;
                File::from(opened.try_clone()?).sync_all()?;
                let made = open_in_root(root, &walked, flags)?;
                fchmod(&made, Mode::from_raw_mode(0o755))?;
                made
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
    }
    Ok(Some(opened))
}

/// Refuses a file install would write, or remove where `writing` is false,
/// that is not a file: a directory, a device, a FIFO, or a socket, where
/// install would fail part way, block, or replace what is there. A file to
/// write is checked where a link at it leads. A link to `/dev/null` masks
/// the file at its path, and each file install writes is one Pamir needs.
/// A file to remove is checked itself, since a link is removed and not
/// followed.
fn check(root: &OwnedFd, asked: &Path, writing: bool) -> io::Result<()> {
    let path = if writing {
        target(root, asked)?
    } else {
        asked.to_path_buf()
    };
    if writing && masks(root, &path, false)? {
        return Err(io::Error::other(
            "it is masked, a link to /dev/null, and Pamir needs it: remove the link and run \
             install again",
        ));
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Errno::INVAL.into());
    };
    let walk = if writing { Walk::Check } else { Walk::Find };
    let Some(holding) = directory(root, parent, walk)? else {
        return Ok(());
    };
    // A write puts the file under another name first, and a removal
    // removes that name too. Only a directory there would not go.
    match statat(&holding, temporary(name), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
            return Err(io::Error::other(format!(
                "{} is a directory in the way of its temporary file",
                parent.join(temporary(name)).display()
            )));
        }
        Ok(_) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let kind = match statat(&holding, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => FileType::from_raw_mode(stat.st_mode),
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let what = match kind {
        FileType::RegularFile => return Ok(()),
        FileType::Symlink if !writing => return Ok(()),
        FileType::Symlink => "a link",
        FileType::Directory => "a directory",
        FileType::Fifo => "a FIFO",
        FileType::Socket => "a socket",
        FileType::CharacterDevice | FileType::BlockDevice => "a device",
        FileType::Unknown => "of an unknown type",
    };
    if path == asked {
        return Err(io::Error::other(format!("it is {what}, not a file")));
    }
    Err(io::Error::other(format!(
        "it leads to {}, and that is {what}, not a file",
        path.display()
    )))
}

/// The file `path` under `root` names: `path` itself, or, where `path` is a
/// link, the file the link names, resolved under `root` in turn, so that a
/// link at a file install writes is kept.
fn target(root: &OwnedFd, path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    for _ in 0..=LINKS_FOLLOWED {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(path);
        };
        let Some(holding) = directory(root, parent, Walk::Check)? else {
            return Ok(path);
        };
        match statat(&holding, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                let link = PathBuf::from(OsString::from_vec(
                    readlinkat(&holding, name, Vec::new())?.into_bytes(),
                ));
                let joined = match link.strip_prefix("/") {
                    Ok(absolute) => absolute.to_path_buf(),
                    Err(_) => path_from_root(root, &holding)?.join(link),
                };
                path = resolved(root, &joined)?;
            }
            Ok(_) | Err(Errno::NOENT) => return Ok(path),
            Err(error) => return Err(error.into()),
        }
    }
    Err(Errno::LOOP.into())
}

/// The path from the root of the directory `opened`, by the kernel's record
/// of it. A link on the way to the directory is resolved, as the kernel
/// resolves a relative link from the directory that holds it.
fn path_from_root(root: &OwnedFd, opened: &OwnedFd) -> io::Result<PathBuf> {
    let real = |descriptor: &OwnedFd| -> io::Result<PathBuf> {
        let link = readlinkat(
            CWD,
            format!("/proc/self/fd/{}", descriptor.as_raw_fd()),
            Vec::new(),
        )?;
        Ok(PathBuf::from(OsString::from_vec(link.into_bytes())))
    };
    real(opened)?
        .strip_prefix(real(root)?)
        .map(Path::to_path_buf)
        .map_err(|_| io::Error::other("a directory resolved outside the root"))
}

/// `path`, from the root, with its directory resolved by the kernel under
/// `root`, so that each `..` is taken from wherever a link before it leads.
/// Where the directory is missing, the deepest directory on the way that is
/// there is resolved, and the names past it follow.
fn resolved(root: &OwnedFd, path: &Path) -> io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(fold(path));
    };
    let parts: Vec<Component> = parent.components().collect();
    for there in (0..=parts.len()).rev() {
        let prefix: PathBuf = parts[..there].iter().collect();
        let prefix = if prefix.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            prefix
        };
        let opened = match open_in_root(
            root,
            &prefix,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        ) {
            Ok(opened) => opened,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        let past = &parts[there..];
        // A `..` past a missing directory names nothing the kernel would
        // find, so there is no file there to write.
        if past.contains(&Component::ParentDir) {
            return Err(io::Error::other(format!(
                "{} climbs out of a directory that is not there, and names nothing",
                path.display()
            )));
        }
        let mut resolved = path_from_root(root, &opened)?;
        resolved.extend(past.iter().filter(|part| **part != Component::CurDir));
        return Ok(resolved.join(name));
    }
    Err(Errno::NOENT.into())
}

/// `path`, from the root, with each `.` dropped and each `..` folded into the
/// name before it. A `..` at the root stays there, as the kernel holds a
/// path resolved under a root.
fn fold(path: &Path) -> PathBuf {
    let mut folded = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => folded.push(name),
            Component::ParentDir => {
                folded.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    folded
}

/// The name a file is written under before it is renamed into place.
fn temporary(name: &OsStr) -> OsString {
    let mut temporary = name.to_os_string();
    temporary.push(".new");
    temporary
}

/// Reads the file `opened`, opened without blocking, and refuses anything
/// but a file: a FIFO would block the read, and a device such as
/// `/dev/zero` would never end it.
fn read_file(opened: OwnedFd) -> io::Result<(Vec<u8>, Stat)> {
    let stat = fstat(&opened)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::other("it is not a file"));
    }
    let mut bytes = Vec::new();
    File::from(opened).read_to_end(&mut bytes)?;
    Ok((bytes, stat))
}

/// Writes `contents` to `path` under `root`, readable by all whatever the
/// caller's umask is, since systemd reads each file and an operator may.
/// Every step goes through the directory that holds the file, opened under
/// `root`, so nothing leads out of `root`. A file that already holds
/// `contents`, owned by the user install runs as, is left as it is, and
/// given that mode where it lacks it. Otherwise the file is written
/// under another name, made new with its mode, synced, and renamed into
/// place, so a crash leaves the old file or the new one, and never a part or
/// an empty file. A link at `path` is kept, and the file it names, under
/// `root`, is replaced. `shown` is the root, made canonical, for errors.
fn write(shown: &Path, root: &OwnedFd, path: &Path, contents: &str) -> Result<bool, String> {
    let fail = |error: io::Error| format!("{}: {error}", shown.join(path).display());
    let path = target(root, path).map_err(fail)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(fail(Errno::INVAL.into()));
    };
    let holding = directory(root, parent, Walk::Make)
        .map_err(fail)?
        .ok_or_else(|| fail(Errno::NOENT.into()))?;
    // The check before the first write may be out of date. A FIFO opened
    // without blocking cannot hang install, and the file opened is the one
    // checked.
    let held = match openat(
        &holding,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => {
            let checked = opened.try_clone().map_err(fail)?;
            let (bytes, stat) = read_file(opened).map_err(fail)?;
            Some((checked, bytes, stat))
        }
        Err(Errno::NOENT) => None,
        Err(error) => return Err(fail(error.into())),
    };
    if let Some((checked, bytes, stat)) = &held
        && bytes == contents.as_bytes()
        && stat.st_uid == geteuid().as_raw()
    {
        // A mode alone is mended in place: the text systemd reads is the
        // same, so nothing needs a reload.
        if stat.st_mode & 0o7777 != 0o644 {
            fchmod(checked, Mode::from_raw_mode(0o644)).map_err(|error| fail(error.into()))?;
        }
        // A crash between making the other name and the rename leaves it.
        match unlinkat(&holding, temporary(name), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(fail(error.into())),
        }
        return Ok(false);
    }
    let writing = temporary(name);
    match unlinkat(&holding, &writing, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(fail(error.into())),
    }
    let made = openat(
        &holding,
        &writing,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )
    .map_err(|error| fail(error.into()))?;
    let placed = || -> io::Result<()> {
        // A stricter umask takes bits from the mode given at the making.
        fchmod(&made, Mode::from_raw_mode(0o644))?;
        let mut file = File::from(made.try_clone()?);
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        renameat(&holding, &writing, &holding, name)?;
        Ok(())
    };
    if let Err(error) = placed() {
        // A file left half written under the other name would only be
        // replaced at the next run.
        let _removed = unlinkat(&holding, &writing, AtFlags::empty());
        return Err(fail(error));
    }
    File::from(holding.try_clone().map_err(fail)?)
        .sync_all()
        .map_err(fail)?;
    Ok(true)
}

/// Removes `path` under `root`, where it is there, and says whether it
/// was. Its directory is kept, so that the directory's change time records
/// the removal.
fn remove(shown: &Path, root: &OwnedFd, path: &Path) -> Result<bool, String> {
    let fail = |error: io::Error| format!("{}: {error}", shown.join(path).display());
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(fail(Errno::INVAL.into()));
    };
    let Some(holding) = directory(root, parent, Walk::Find).map_err(fail)? else {
        return Ok(false);
    };
    // A crash in an earlier write may have left the other name, and it goes
    // too.
    match unlinkat(&holding, temporary(name), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(fail(error.into())),
    }
    match unlinkat(&holding, name, AtFlags::empty()) {
        Ok(()) => {}
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(fail(error.into())),
    }
    File::from(holding).sync_all().map_err(fail)?;
    Ok(true)
}
