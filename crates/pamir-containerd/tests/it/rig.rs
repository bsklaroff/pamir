//! The containerd a test runs against: the fake, or a real one.
//!
//! A test runs against the fake unless `PAMIR_TEST_CONTAINERD` names a
//! containerd binary. The rig then starts that containerd for the test,
//! under rootlesskit in a systemd user scope of its own. rootlesskit gives
//! containerd a user namespace, a mount namespace, and a delegated cgroup.
//! The rig kills the scope when it is dropped. It refuses to run as root,
//! since as root nothing would keep containerd's mounts and cgroups inside
//! the scope.
//!
//! The client under test reaches either containerd through a [`Proxy`].
//! The proxy holds, refuses, and records calls as a test asks. The fake's clock
//! is paused, so a test's waits take no time. A real containerd's answers
//! take real time, and the clock runs.
//!
//! A test killed at its timeout runs no cleanup. Each rig holds a lock on a
//! file of its own while it lives, and the kernel lets the lock go when the
//! test's process ends. The first rig of each process removes the
//! directories and the scope of every rig whose lock it can take.

use std::{
    collections::BTreeSet,
    env,
    error::Error,
    ffi::OsString,
    fs::{self, File, Permissions},
    hash::{BuildHasher, Hasher, RandomState},
    io::{self, ErrorKind},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio, id},
    sync::{
        Once, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    thread::sleep as sleep_blocking,
    time::Duration,
};

use pamir_containerd::{
    api::containerd::{
        services::{
            leases::v1::{CreateRequest, DeleteRequest},
            tasks::v1::{GetRequest, KillRequest},
        },
        v1::types::Status as ProcessStatus,
    },
    client::{Containerd, DEADLINE},
};
use pamir_containerd_fake::Fake;
use pamir_image_store::namespace::ContainerdNamespace;
use prost::bytes::Bytes;
use rustix::process::{Pid, Signal, geteuid, getuid, kill_process};
use tokio::{
    net::UnixStream,
    time::{pause, sleep, timeout},
};
use tonic::{Code, Status};

use crate::{proxy::Proxy, registry::Registry};

/// The program every test container runs, as its arguments. It ends with
/// status 3 at `SIGUSR1`, and at `SIGUSR2` reads `yes` without end into
/// memory, until the kernel kills it for want of memory. The shell drops
/// the NUL bytes of a command's output, so it could not read `/dev/zero`
/// into memory.
pub(crate) const PROGRAM: [&str; 4] = [
    "/bin/busybox",
    "sh",
    "-c",
    "trap 'exit 3' USR1; trap 'a=$(/bin/busybox yes)' USR2; \
     while :; do /bin/busybox sleep 0.1; done",
];

/// The signal that ends [`PROGRAM`] with status 3.
const EXIT_SIGNAL: Signal = Signal::USR1;

/// The signal that has [`PROGRAM`] use memory without end.
const MEMORY_SIGNAL: Signal = Signal::USR2;

/// The longest a real containerd takes to start or to stop, and the longest
/// a container's program takes to stop on a signal.
const LONGEST_START: Duration = Duration::from_secs(30);

/// A fake or real containerd, the proxy in front of it, and a client of it.
pub(crate) struct Rig {
    pub(crate) containerd: Containerd,
    pub(crate) proxy: Proxy,
    /// A client of containerd's own socket, for the rig's calls. No fault
    /// reaches them, and no record shows them.
    direct: Containerd,
    backend: Backend,
    /// Dropped last, once nothing uses the directories.
    _scratch: Scratch,
}

enum Backend {
    Fake(Fake),
    Real(Real),
}

impl Rig {
    /// Starts the containerd the environment asks for, and the proxy in
    /// front of it.
    pub(crate) async fn start() -> Result<Rig, Box<dyn Error>> {
        let scratch = Scratch::new()?;
        let (backend, upstream) = match env::var_os("PAMIR_TEST_CONTAINERD") {
            Some(binary) => {
                let real = Real::start(binary, &scratch).await?;
                let socket = real.socket.clone();
                (Backend::Real(real), socket)
            }
            None => {
                // The fake's timers then run on the test's clock. The clock
                // is paused once for each runtime, and each test starts one
                // rig.
                pause();
                let fake = Fake::start(&scratch.runtime)?;
                let socket = fake.socket().to_owned();
                (Backend::Fake(fake), socket)
            }
        };
        let proxy = Proxy::start(&scratch.runtime.join("proxy.sock"), &upstream)?;
        Ok(Rig {
            containerd: Containerd::new(proxy.socket(), DEADLINE),
            proxy,
            direct: Containerd::new(&upstream, DEADLINE),
            backend,
            _scratch: scratch,
        })
    }

    /// Another client of the same containerd, through the proxy, with a
    /// deadline of its own.
    pub(crate) fn client(&self, deadline: Duration) -> Containerd {
        Containerd::new(self.proxy.socket(), deadline)
    }

    /// Ends containerd as a containerd that dies ends. Every connection
    /// closes, and the socket answers no more. Its records stay, and so do
    /// its tasks.
    pub(crate) async fn stop(&mut self) -> io::Result<()> {
        self.proxy.stop().await?;
        match &mut self.backend {
            Backend::Fake(fake) => fake.stop().await,
            Backend::Real(real) => real.stop().await,
        }
    }

    /// Starts a stopped containerd again.
    pub(crate) async fn resume(&mut self) -> io::Result<()> {
        match &mut self.backend {
            Backend::Fake(fake) => fake.resume()?,
            Backend::Real(real) => real.resume().await?,
        }
        self.proxy.listen()
    }

    /// Runs containerd's collector, and returns once it has run.
    /// containerd runs it when a lease is deleted with `sync`, so the rig
    /// makes a lease and deletes it.
    pub(crate) async fn collect(&self, namespace: &ContainerdNamespace) -> Result<(), Status> {
        let calls = self.direct.namespace(namespace);
        let id = "pamir-test-collect".to_owned();
        calls
            .leases()
            .create(CreateRequest {
                id: id.clone(),
                labels: [].into(),
            })
            .await?;
        calls
            .leases()
            .delete(DeleteRequest { id, sync: true })
            .await?;
        Ok(())
    }

    /// Serves an image for a pull: its manifest's media type, and its blobs
    /// with the manifest first. Returns the reference that names the image
    /// to a pull.
    pub(crate) async fn serve(
        &mut self,
        repository: &str,
        tag: &str,
        media_type: &str,
        blobs: Vec<Bytes>,
    ) -> io::Result<String> {
        match &mut self.backend {
            Backend::Fake(fake) => {
                let reference = format!("registry.example/{repository}:{tag}");
                fake.serve(&reference, media_type, blobs);
                Ok(reference)
            }
            Backend::Real(real) => {
                let registry = match &mut real.registry {
                    Some(registry) => registry,
                    None => real.registry.insert(Registry::start().await?),
                };
                Ok(registry.serve(repository, tag, media_type, blobs))
            }
        }
    }

    /// The bytes of [`PROGRAM`]'s binary. The fake runs nothing, and takes
    /// any bytes for it.
    pub(crate) fn program(&self) -> io::Result<Vec<u8>> {
        match &self.backend {
            Backend::Fake(_) => Ok(b"a program the fake does not run".to_vec()),
            Backend::Real(_) => {
                let path = env::var_os("PATH").unwrap_or_default();
                let busybox = env::split_paths(&path)
                    .map(|directory| directory.join("busybox"))
                    .find(|candidate| candidate.is_file())
                    .ok_or_else(|| io::Error::other("busybox is not on PATH"))?;
                fs::read(busybox)
            }
        }
    }

    /// Ends a container's program with status 3, as a program that ends by
    /// itself does.
    pub(crate) async fn exit(
        &self,
        namespace: &ContainerdNamespace,
        container: &str,
    ) -> Result<(), Box<dyn Error>> {
        match &self.backend {
            Backend::Fake(fake) => Ok(fake.exit(namespace.as_str(), container, 3)?),
            Backend::Real(_) => self.signal(namespace, container, EXIT_SIGNAL).await,
        }
    }

    /// Has a container's program killed for want of memory.
    pub(crate) async fn kill_for_memory(
        &self,
        namespace: &ContainerdNamespace,
        container: &str,
    ) -> Result<(), Box<dyn Error>> {
        match &self.backend {
            Backend::Fake(fake) => Ok(fake.kill_for_memory(namespace.as_str(), container)?),
            Backend::Real(_) => self.signal(namespace, container, MEMORY_SIGNAL).await,
        }
    }

    /// Signals a container's program until its task stops. The program is
    /// its pid namespace's first process, and the kernel drops a signal it
    /// has no handler for. A signal sent before the shell sets its trap is
    /// lost, so the rig sends it again.
    async fn signal(
        &self,
        namespace: &ContainerdNamespace,
        container: &str,
        signal: Signal,
    ) -> Result<(), Box<dyn Error>> {
        let calls = self.direct.namespace(namespace);
        let stopped = async {
            loop {
                let process = calls
                    .tasks()
                    .get(GetRequest {
                        container_id: container.to_owned(),
                        ..GetRequest::default()
                    })
                    .await?
                    .into_inner()
                    .process
                    .unwrap_or_default();
                if process.status == i32::from(ProcessStatus::Stopped) {
                    return Ok::<(), Status>(());
                }
                let killed = calls
                    .tasks()
                    .kill(KillRequest {
                        container_id: container.to_owned(),
                        signal: signal.as_raw().unsigned_abs(),
                        ..KillRequest::default()
                    })
                    .await;
                // The shim answers NotFound for a program that ended since
                // the question, and the next question says so.
                match killed {
                    Ok(_) => {}
                    Err(status) if status.code() == Code::NotFound => {}
                    Err(status) => return Err(status),
                }
                // The wall clock runs against a real containerd.
                sleep(Duration::from_millis(200)).await;
            }
        };
        timeout(LONGEST_START, stopped)
            .await
            .map_err(|_| "the container's program did not stop")??;
        Ok(())
    }
}

/// The rigs this process has made, counted to name each one.
static RIGS: AtomicU32 = AtomicU32::new(0);

/// The first rig of a process reaps what ended processes left.
static REAPED: Once = Once::new();

/// The directory a test's sockets go in, and the fake's content and
/// snapshots. A socket's path holds at most 107 bytes, so the directory is
/// short. It is under `$XDG_RUNTIME_DIR`, or else under `/tmp` itself and
/// not `$TMPDIR`, named for the user, since every user shares `/tmp`.
/// systemd empties `$XDG_RUNTIME_DIR` when its user's last session ends.
fn runtime_base() -> PathBuf {
    match env::var_os("XDG_RUNTIME_DIR") {
        Some(directory) => PathBuf::from(directory).join("pamir-rig"),
        None => PathBuf::from(format!("/tmp/pamir-rig-{}", getuid().as_raw())),
    }
}

/// The directory a real containerd's data goes in, under `target/`, so
/// `cargo clean` removes it.
fn data_base() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("pamir-rig")
}

/// The file a rig holds a lock on for as long as it lives. The kernel lets
/// the lock go when the rig's process ends, however it ends.
fn lock_path(name: &str) -> PathBuf {
    runtime_base().join(format!("{name}.lock"))
}

/// The systemd user scope that holds a rig's real containerd.
fn unit(name: &str) -> String {
    format!("pamir-test-{name}.scope")
}

/// Makes a directory and every directory in it removable. The kernel makes
/// overlayfs's work directories unreadable. A directory already gone is
/// left as it is.
fn make_removable(directory: &Path) {
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let _ = fs::set_permissions(directory, Permissions::from_mode(metadata.mode() | 0o700));
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        make_removable(&entry.path());
    }
}

/// Removes a directory and all it holds. A directory already gone refuses
/// this, with nothing to report.
fn remove(directory: &Path) {
    make_removable(directory);
    let _ = fs::remove_dir_all(directory);
}

/// The names of the rigs that have a systemd scope.
fn scopes() -> Vec<String> {
    let Ok(output) = Command::new("systemctl")
        .args(["--user", "list-units", "--plain", "--no-legend"])
        .arg(unit("*"))
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|unit| unit.strip_prefix("pamir-test-")?.strip_suffix(".scope"))
        .map(str::to_owned)
        .collect()
}

/// Kills the scope and removes the directories of each rig whose process
/// ended without cleaning up, as one killed at its timeout does. A rig is
/// gone where this process can take its lock, or where its lock file is
/// gone and its process has ended. A rig makes its lock file before
/// anything else, and removes it last. The process's end is asked too,
/// since a run with another `$XDG_RUNTIME_DIR` keeps its lock files where
/// this one does not look. A run with no systemd user manager finds no
/// scope.
fn reap() {
    let mut names: BTreeSet<String> = scopes().into_iter().collect();
    for base in [runtime_base(), data_base()] {
        for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            names.insert(name.strip_suffix(".lock").unwrap_or(&name).to_owned());
        }
    }
    for name in names {
        let lock = lock_path(&name);
        let held = match File::open(&lock) {
            Ok(file) => match file.try_lock() {
                // A rig may have made the lock file again since this one was
                // opened, so the lock counts only where the path still names
                // the file that was opened.
                Ok(()) if same_file(&file, &lock) => Some(file),
                Ok(()) | Err(_) => continue,
            },
            Err(error) if error.kind() == ErrorKind::NotFound && ended(&name) => None,
            Err(_) => continue,
        };
        kill_scope(&unit(&name));
        remove(&runtime_base().join(&name));
        remove(&data_base().join(&name));
        let _ = fs::remove_file(&lock);
        drop(held);
    }
}

/// Returns `true` if a rig's name, `<pid>-<run>-<count>`, names a process
/// that has ended.
fn ended(name: &str) -> bool {
    name.split_once('-')
        .and_then(|(pid, _)| pid.parse::<u32>().ok())
        .is_some_and(|pid| !Path::new("/proc").join(pid.to_string()).exists())
}

/// Kills a user scope and every process in it, and waits until the scope
/// has ended, for no longer than [`LONGEST_START`] on the wall clock. A
/// scope already gone refuses the kill, with nothing to report.
fn kill_scope(unit: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "kill", "--signal=KILL", unit])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // A `systemctl` that cannot be run has no scope to wait for.
    let gone = || {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_or(true, |status| !status.success())
    };
    let mut waited = Duration::ZERO;
    while !gone() && waited < LONGEST_START {
        sleep_blocking(Duration::from_millis(10));
        waited += Duration::from_millis(10);
    }
}

/// The part of a rig's name that sets this run apart from another whose
/// process has the same id, as one in a pid namespace of its own does.
fn run() -> &'static str {
    static RUN: OnceLock<String> = OnceLock::new();
    RUN.get_or_init(|| {
        format!(
            "{:08x}",
            RandomState::new().build_hasher().finish() & 0xffff_ffff
        )
    })
}

/// Returns `true` if a path names the file a handle has open.
fn same_file(file: &File, path: &Path) -> bool {
    let found = fs::metadata(path).map(|found| (found.dev(), found.ino()));
    let held = file.metadata().map(|held| (held.dev(), held.ino()));
    match (found, held) {
        (Ok(found), Ok(held)) => found == held,
        (Err(_), _) | (_, Err(_)) => false,
    }
}

/// Makes a rig's lock file and takes its lock. Another process's reaper may
/// take the lock between the two steps, and remove the file. The rig then
/// holds a lock on a file nobody can find, so it makes the file again.
fn lock(name: &str) -> io::Result<File> {
    let path = lock_path(name);
    loop {
        let file = File::create(&path)?;
        file.lock()?;
        if same_file(&file, &path) {
            return Ok(file);
        }
    }
}

/// A rig's lock and directories, named for the test's process and the
/// rig's count: a short directory for sockets, and one under `target/` for a
/// real containerd's data. All of them go with the rig.
struct Scratch {
    name: String,
    runtime: PathBuf,
    data: PathBuf,
    _lock: File,
}

impl Scratch {
    fn new() -> io::Result<Scratch> {
        // The reap blocks the test's thread for a moment. A test can afford
        // that.
        REAPED.call_once(reap);
        let name = format!(
            "{}-{}-{}",
            id(),
            run(),
            RIGS.fetch_add(1, Ordering::Relaxed)
        );
        // rootlesskit's API socket is the longest path the rig makes there.
        let longest = runtime_base().join(&name).join("rootlesskit/api.sock");
        if longest.as_os_str().len() > 107 {
            return Err(io::Error::other(format!(
                "{} is longer than a socket's path may be: set a shorter $XDG_RUNTIME_DIR",
                longest.display()
            )));
        }
        fs::create_dir_all(runtime_base())?;
        let lock = lock(&name)?;
        let runtime = runtime_base().join(&name);
        let data = data_base().join(&name);
        fs::create_dir_all(&runtime)?;
        Ok(Scratch {
            name,
            runtime,
            data,
            _lock: lock,
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove(&self.runtime);
        remove(&self.data);
        // A file already gone refuses this, with nothing to report. The lock
        // goes with the file's handle, after this.
        let _ = fs::remove_file(lock_path(&self.name));
    }
}

/// A real containerd that the rig started.
struct Real {
    /// The directory of containerd's root, its state, its config, and its
    /// log.
    data: PathBuf,
    /// The directory of the sockets: containerd's socket, and rootlesskit's
    /// sockets in its state directory.
    runtime: PathBuf,
    socket: PathBuf,
    /// The systemd user scope that holds containerd and its shims.
    unit: String,
    /// `systemd-run`, which runs rootlesskit in the scope in its own place.
    process: Child,
    registry: Option<Registry>,
}

/// The script containerd runs under. It gives containerd a `/run/containerd`
/// of its own, and runs containerd again each time it ends, except while
/// the file `stopped` exists. It writes the file `idle` while it waits with
/// no containerd running. It kills containerd at `SIGUSR1`.
const SCRIPT: &str = r#"
rm -f /run/containerd
mkdir -p /run/containerd
trap 'kill -KILL "$containerd" 2>/dev/null' USR1
while :; do
    if [ -e "$DIRECTORY/stopped" ]; then
        : > "$DIRECTORY/idle"
        sleep 0.05
        continue
    fi
    rm -f "$DIRECTORY/idle"
    "$CONTAINERD" --config "$DIRECTORY/config.toml" >> "$DIRECTORY/containerd.log" 2>&1 &
    containerd=$!
    wait "$containerd"
    sleep 0.1
done
"#;

impl Real {
    async fn start(binary: OsString, scratch: &Scratch) -> Result<Real, Box<dyn Error>> {
        if geteuid().is_root() {
            return Err(
                "run the system tests as an ordinary user: the rig runs containerd \
                        under rootlesskit"
                    .into(),
            );
        }
        // Only a real containerd keeps data under `target/`.
        fs::create_dir_all(&scratch.data)?;
        let data = scratch.data.clone();
        let runtime = scratch.runtime.clone();
        let socket = runtime.join("c.sock");
        fs::write(
            data.join("config.toml"),
            format!(
                r#"version = 3
root = "{root}"
state = "{state}"
disabled_plugins = [
  "io.containerd.grpc.v1.cri",
  "io.containerd.cri.v1.images",
  "io.containerd.cri.v1.runtime",
  "io.containerd.podsandbox.controller.v1.podsandbox",
]

[grpc]
  address = "{socket}"
"#,
                root = data.join("root").display(),
                state = data.join("state").display(),
                socket = socket.display(),
            ),
        )?;
        fs::write(data.join("run.sh"), SCRIPT)?;
        let unit = unit(&scratch.name);
        let log = File::create(data.join("scope.log"))?;
        let process = Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "-p",
                "Delegate=yes",
            ])
            .arg(format!("--unit={unit}"))
            .args([
                "rootlesskit",
                "--net=host",
                "--copy-up=/run",
                "--pidns",
                "--cgroupns",
                "--evacuate-cgroup2=evac",
            ])
            .arg(format!(
                "--state-dir={}",
                runtime.join("rootlesskit").display()
            ))
            .arg("sh")
            .arg(data.join("run.sh"))
            .env("DIRECTORY", &data)
            .env("CONTAINERD", binary)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let mut real = Real {
            data,
            runtime,
            socket,
            unit,
            process,
            registry: None,
        };
        real.answering().await?;
        Ok(real)
    }

    /// Waits until containerd accepts a connection on its socket. A scope
    /// that ends first is an error, with its log. This waits on the wall
    /// clock.
    async fn answering(&mut self) -> io::Result<()> {
        let wait = async {
            while UnixStream::connect(&self.socket).await.is_err() {
                if self.process.try_wait()?.is_some() {
                    return Err(io::Error::other(format!(
                        "containerd's scope ended: {}",
                        self.logs()
                    )));
                }
                sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        };
        timeout(LONGEST_START, wait)
            .await
            .map_err(|_| io::Error::other(format!("containerd did not start: {}", self.logs())))?
    }

    /// The end of rootlesskit's log and containerd's log, for an error. The
    /// directory that holds them goes with the rig.
    fn logs(&self) -> String {
        let tail = |name: &str| {
            let log = fs::read_to_string(self.data.join(name)).unwrap_or_default();
            let start = log.len().saturating_sub(4096);
            let start = (start..log.len())
                .find(|place| log.is_char_boundary(*place))
                .unwrap_or(log.len());
            log[start..].to_owned()
        };
        format!(
            "\nrootlesskit's log:\n{}\ncontainerd's log:\n{}",
            tail("scope.log"),
            tail("containerd.log")
        )
    }

    /// The process the script runs under: rootlesskit's child.
    fn shell(&self) -> io::Result<Pid> {
        let pid = fs::read_to_string(self.runtime.join("rootlesskit/child_pid"))?;
        let pid = pid.trim().parse().map_err(io::Error::other)?;
        Pid::from_raw(pid).ok_or_else(|| io::Error::other("rootlesskit wrote no child"))
    }

    async fn stop(&mut self) -> io::Result<()> {
        File::create(self.data.join("stopped"))?;
        let idle = self.data.join("idle");
        match fs::remove_file(&idle) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            removed => removed?,
        }
        let shell = self.shell()?;
        // The script may have been starting containerd as the stop came.
        // Each containerd that answers is sent the signal, until the script
        // says it is idle and the socket refuses. This waits on the wall
        // clock.
        let wait = async {
            loop {
                if UnixStream::connect(&self.socket).await.is_ok() {
                    kill_process(shell, Signal::USR1)?;
                } else if idle.exists() {
                    return io::Result::Ok(());
                }
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(LONGEST_START, wait)
            .await
            .map_err(|_| io::Error::other("containerd did not end"))?
    }

    async fn resume(&mut self) -> io::Result<()> {
        fs::remove_file(self.data.join("stopped"))?;
        self.answering().await
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        // Killing the scope ends containerd and every shim it started.
        kill_scope(&self.unit);
        // A kill of the scope that failed leaves the process, so it is
        // killed too, and then waited for. A process already ended refuses
        // the kill, and its status says nothing more.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
