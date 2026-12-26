//! pamird, the only writer of a node's state. It serves the API, holds
//! Pamir's config, runs pods through containerd, keeps the netwall, and serves
//! the image API. It runs as root, and `pamir daemon` runs it.
//!
//! It joins its two roles, the `pamir-control` and `pamir-worker` crates,
//! by an in-memory pipe that carries the worker API, as a remote node's
//! connection would, so neither calls into the other.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    fs,
    io::{self, ErrorKind},
    path::Path,
    process::ExitCode,
};

use pamir_control::{
    directories::Places,
    role::{ControlRole, SyncError},
};
use pamir_database::{Database, DatabaseFailed, OpenError, Outcome, Settings};
use pamir_grpc_transport::sync::resync;
use pamir_netwall::{SETTINGS_PATH, Settings as NodeSettings};
use pamir_records::{
    control::Control,
    worker::{Worker, WorkerChange},
};
use pamir_service_lifecycle::{
    Clock,
    paths::{LOGS, NAMESPACES, REGISTRY_API_SOCKET, RELAY_API_SOCKET, RUN},
    socket::bind,
};
use pamir_worker::{
    directories::{DirectoryError, Ids, ids, make_directories},
    role::{Facts, WorkerRole},
};
use pamir_worker_api::{client, serve};
use tokio::{io::duplex, select, spawn, task::JoinHandle};
use tracing::{debug, info};

/// The control role's store.
const CONTROL_STORE: &str = "/var/lib/pamir/control";

/// The worker role's store.
const WORKER_STORE: &str = "/var/lib/pamir/worker";

/// The mode of the socket the relay dials, which its group may open.
const RELAY_SOCKET_MODE: u32 = 0o660;

/// The version of the wire format that this release's netshim speaks.
const NETSHIM_WIRE_FORMAT: u32 = 1;

/// The bytes the pipe between the roles holds in each direction before a
/// writer waits.
const PIPE_BUFFER: usize = 256 * 1024;

/// The reason pamird ended.
#[derive(Debug)]
pub enum PamirdError {
    /// A role's store could not be opened.
    Open(OpenError),
    /// A role's store failed.
    Failed(DatabaseFailed),
    /// A role's thread could not be started.
    Thread(io::Error),
    /// The settings of `pamird.conf` could not be read, or the worker role
    /// refused to apply them.
    Settings(String),
    /// The relay's group could not be read.
    Owners(String),
    /// The runtime directories could not be made.
    Directories(DirectoryError),
    /// The socket that the relay dials could not be bound.
    RelaySocket(io::Error),
    /// The pipe between the roles could not be joined.
    Pipe(hyper::Error),
    /// The roles can sync no more: the worker role was built with another
    /// schema of the worker API, the registry's socket could not be bound, or
    /// the pipe between them is gone.
    Sync(Option<SyncError>),
    /// The task that syncs with the worker role ended without an answer,
    /// such as by a panic.
    SyncTask(String),
}

impl Display for PamirdError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            PamirdError::Open(error) => Display::fmt(error, formatter),
            PamirdError::Failed(error) => Display::fmt(error, formatter),
            PamirdError::Thread(error) => {
                write!(formatter, "a role's thread failed to start: {error}")
            }
            PamirdError::Settings(reason) | PamirdError::Owners(reason) => {
                formatter.write_str(reason)
            }
            PamirdError::Directories(error) => Display::fmt(error, formatter),
            PamirdError::RelaySocket(error) => {
                write!(
                    formatter,
                    "`{RELAY_API_SOCKET}` could not be bound: {error}"
                )
            }
            PamirdError::Pipe(error) => write!(formatter, "the roles' pipe failed: {error}"),
            PamirdError::Sync(Some(error)) => {
                write!(formatter, "the roles can sync no more: {error}")
            }
            PamirdError::Sync(None) => {
                formatter.write_str("the roles can sync no more: the pipe between them is gone")
            }
            PamirdError::SyncTask(error) => {
                write!(
                    formatter,
                    "the task that syncs with the worker role ended: {error}"
                )
            }
        }
    }
}

impl Error for PamirdError {}

/// The two roles joined by the pipe: the worker role serving the worker API
/// on one end, and the control role syncing with it on the other, on a new
/// sync stream after each one ends.
pub struct Joined {
    serving: JoinHandle<Result<(), hyper::Error>>,
    syncing: JoinHandle<Option<SyncError>>,
}

impl Joined {
    /// Resolves when the roles can sync no more, with the reason.
    pub async fn ended(&mut self) -> PamirdError {
        select! {
            // The syncing drops its end of the pipe as it ends, which ends the
            // serving too, so the one that knows the reason is looked at first.
            biased;
            ended = &mut self.syncing => match ended {
                Ok(ended) => PamirdError::Sync(ended),
                Err(error) => PamirdError::SyncTask(error.to_string()),
            },
            _ = &mut self.serving => PamirdError::Sync(None),
        }
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        self.syncing.abort();
        self.serving.abort();
    }
}

/// Joins the roles by an in-memory pipe: the worker role serves the worker
/// API on one end, and the control role syncs with it through a client of
/// the other, as it would with a worker on another node. When the sync
/// stream ends, as when a change is not stored, a resync follows after a
/// pause, and says everything again.
pub async fn join(control: ControlRole, worker: WorkerRole) -> Result<Joined, hyper::Error> {
    let (control_end, worker_end) = duplex(PIPE_BUFFER);
    let serving = spawn(serve(worker_end, worker));
    let pipe = pamir_grpc_transport::client(control_end).await?;
    let syncing = spawn(async move {
        let worker = client(pipe.clone());
        resync(
            &pipe,
            "the worker role",
            || {
                let (control, worker) = (control.clone(), worker.clone());
                async move { control.sync(worker).await }
            },
            |error| match error {
                SyncError::Schema { .. } | SyncError::RegistrySocket { .. } => true,
                SyncError::Call(_)
                | SyncError::Cut
                | SyncError::Behind(_)
                | SyncError::NotStored(_) => false,
            },
        )
        .await
    });
    Ok(Joined { serving, syncing })
}

/// Reads the settings of `pamird.conf`, or the default of each where the file
/// is missing, and records them as the worker role applies them. The worker
/// refuses a range that would change while a run depends on it, and pamird
/// then does not start.
async fn apply_settings(worker: &WorkerRole) -> Result<(), PamirdError> {
    let path = Path::new("/").join(SETTINGS_PATH);
    let settings = match fs::read_to_string(&path) {
        Ok(text) => text
            .parse::<NodeSettings>()
            .map_err(|error| PamirdError::Settings(format!("`{}`: {error}", path.display())))?,
        Err(error) if error.kind() == ErrorKind::NotFound => NodeSettings::default(),
        Err(error) => {
            return Err(PamirdError::Settings(format!(
                "`{}`: {error}",
                path.display()
            )));
        }
    };
    let change = WorkerChange::ApplySettings {
        address_range: settings.range.to_string(),
        uplinks: settings.uplinks.to_string(),
        id_range: settings.id_range_in_force().to_string(),
    };
    match worker.hand(change).await {
        Outcome::Stored(_) => Ok(()),
        Outcome::Refused(refusal) => Err(PamirdError::Settings(format!(
            "`{}` cannot be applied: {refusal}",
            path.display()
        ))),
        Outcome::NotStored(not_stored) => Err(PamirdError::Settings(format!(
            "`{}` was not recorded as applied: {not_stored:?}",
            path.display()
        ))),
    }
}

/// The numbers of the users and groups that own what pamird makes.
fn owners() -> Result<Ids, PamirdError> {
    let group = fs::read_to_string("/etc/group")
        .map_err(|error| PamirdError::Owners(format!("`/etc/group`: {error}")))?;
    ids(&group).map_err(|error| PamirdError::Owners(error.to_string()))
}

/// Runs pamird until it is asked to stop.
pub fn run() -> ExitCode {
    pamir_service_lifecycle::run(|service| async move {
        info!(version = env!("CARGO_PKG_VERSION"), "started");
        let owners = owners()?;
        // `/run` is emptied at every boot, and nothing but pamird makes this
        // directory in it, so a start that finds none is the first since the
        // machine started.
        let machine_restarted = !Path::new(RUN).exists();
        make_directories(Path::new("/"), owners).map_err(PamirdError::Directories)?;
        let (control_store, _) =
            Database::<Control>::open(&service, "control-db", Settings::new(CONTROL_STORE))
                .await
                .map_err(PamirdError::Open)?;
        let (worker_store, _) =
            Database::<Worker>::open(&service, "worker-db", Settings::new(WORKER_STORE))
                .await
                .map_err(PamirdError::Open)?;
        let clock = Clock::system();
        let (worker, mut steps) = WorkerRole::new(
            &service,
            worker_store,
            Facts {
                release: env!("CARGO_PKG_VERSION").to_owned(),
                netshim_wire_format: NETSHIM_WIRE_FORMAT,
                ..Facts::default()
            },
            clock,
            LOGS.into(),
        )
        .map_err(PamirdError::Thread)?;
        apply_settings(&worker).await?;
        worker.remove_stray_output().await;
        let control = ControlRole::new(
            control_store,
            clock,
            Places {
                registry_socket: REGISTRY_API_SOCKET.into(),
                namespaces: NAMESPACES.into(),
                socket_user: owners.root_user,
                socket_group: owners.relay_group,
            },
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        control.make_directories();
        if !machine_restarted {
            worker.tell_relay_of_running_runs();
        }
        let relay = bind(
            Path::new(RELAY_API_SOCKET),
            RELAY_SOCKET_MODE,
            Some(owners.relay_group),
        )
        .map_err(PamirdError::RelaySocket)?;
        spawn(worker.clone().keep_relay(relay));
        spawn(worker.clone().sweep_runs());
        spawn(control.clone().keep_directories());
        spawn(async move {
            // The pod runner that takes these steps is not built yet.
            while let Some(step) = steps.recv().await {
                debug!(?step, "a step for the pod runner");
            }
        });
        let mut joined = join(control.clone(), worker.clone())
            .await
            .map_err(PamirdError::Pipe)?;
        let mut stop = service.stop();
        select! {
            () = control.wait_in_step(true) => {}
            () = stop.requested() => return Ok(()),
            failed = control.database().failed() => return Err(PamirdError::Failed(failed)),
            failed = worker.database().failed() => return Err(PamirdError::Failed(failed)),
            ended = joined.ended() => return Err(ended),
        }
        // A control store put back from an older copy may show a pod as over
        // that its worker has run since, so nothing is swept before the
        // worker's statuses are taken.
        spawn(control.clone().sweep_pods());
        service.ready();
        info!("ready");
        select! {
            () = stop.requested() => Ok(()),
            failed = control.database().failed() => Err(PamirdError::Failed(failed)),
            failed = worker.database().failed() => Err(PamirdError::Failed(failed)),
            ended = joined.ended() => Err(ended),
        }
    })
}
