//! The control role's handle on its records, and its side of the worker API.
//! Every change is acted on once it is on disk, by what it says: a statement
//! for the worker, and an event for whoever watches. One task acts on every
//! change, in the order the store took them. [`ControlRole::hand`] waits for
//! one change. The control role keeps a worker in step by
//! [`ControlRole::sync`], the sync stream, one call of the worker API's `Sync`:
//! a full sync both ways, and then incremental updates while the stream lasts.
//! It takes all of the worker's statuses as one change, and then hands each
//! change of what the worker says as it reads it, without waiting for the one
//! before, so the changes share commits.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    ops::ControlFlow,
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use pamir_database::{Changes, Database, NotStored, Outcome, Role, answers, follow};
use pamir_grpc_transport::{
    Connection, outbox,
    sync::{Behind, ListError, STREAM_BUFFER, Sending, Told, full_list},
};
use pamir_records::{
    control::{
        AllStatuses, Configuration, Control, ControlChange, ControlEffect, ControlRefusal,
        ControlState, Removal, Start, desired_pod, desired_pods, fill_namespace_config,
        fill_worker_config, next_removal, removing_pods,
    },
    shared::{
        PodKey,
        schema::{Manager, PodSpec},
    },
};
use pamir_service_lifecycle::{Backoff, Clock};
use pamir_worker_api::{
    SCHEMA_HASH,
    schema::{
        Complete, DesiredPod, GetWorkerRequest, NamespaceRemoved, PodRemoved, SyncRequest,
        SyncResponse, sync_request, sync_response, worker_service_client::WorkerServiceClient,
    },
};
use prost_types::Timestamp;
use rustix::{
    io::Errno,
    rand::{GetRandomFlags, getrandom},
};
use tokio::{
    select,
    sync::{Notify, broadcast, mpsc, watch},
    time::{Duration, sleep},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};
use tracing::warn;

use crate::{
    directories::{Places, reconcile_namespace_directories},
    registry::RegistryEnd,
};

/// The first wait before the control role makes the namespaces' directories
/// again, after one failed.
const FIRST_DIRECTORIES_WAIT: Duration = Duration::from_secs(1);

/// The longest wait before the control role makes the namespaces' directories
/// again.
const LONGEST_DIRECTORIES_WAIT: Duration = Duration::from_secs(60);

/// The events a watcher may fall behind by before it misses some.
const WATCHED: usize = 1024;

/// The control role: its records, the worker and the registry it keeps in
/// step, and the directories it keeps beside them.
#[derive(Clone)]
pub struct ControlRole {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct Shared {
    changes: Changes<ControlRole>,
    clock: Clock,
    pub(crate) places: Places,
    pub(crate) release: String,
    pub(crate) registry: RegistryEnd,
    /// Where the changes for the worker are queued, on the stream that is open.
    worker: Sending<Item>,
    /// Whether everything the worker should hold is on its way to it.
    in_step: watch::Sender<bool>,
    watchers: broadcast::Sender<ControlEffect>,
    /// Told when a namespace's socket directory could not be made, for the task
    /// that tries again.
    directories_failed: Notify,
}

/// The reason the sync stream with a worker ended.
#[derive(Debug)]
pub enum SyncError {
    /// A call failed, or the stream broke.
    Call(Status),
    /// The worker was built with another schema of the worker API.
    Schema { release: String },
    /// The socket that the registry dials could not be bound.
    RegistrySocket { path: PathBuf, error: io::Error },
    /// The worker left too much of what it is told unread.
    Behind(Behind),
    /// The worker's statuses ended before their `Complete`, so none of them
    /// was taken.
    Cut,
    /// A change of what the worker said was not stored.
    NotStored(NotStored),
}

impl Display for SyncError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Call(status) => write!(formatter, "the worker API failed: {status}"),
            SyncError::Schema { release } => write!(
                formatter,
                "the worker, of release {release:?}, was built with another schema of the worker \
                 API than this pamird"
            ),
            SyncError::RegistrySocket { path, error } => {
                write!(
                    formatter,
                    "`{}` could not be bound: {error}",
                    path.display()
                )
            }
            SyncError::Behind(behind) => Display::fmt(behind, formatter),
            SyncError::Cut => formatter.write_str("the worker's statuses were cut short"),
            SyncError::NotStored(not_stored) => write!(
                formatter,
                "a change of what the worker said was not stored: {not_stored:?}"
            ),
        }
    }
}

impl Error for SyncError {}

impl From<Status> for SyncError {
    fn from(status: Status) -> SyncError {
        SyncError::Call(status)
    }
}

impl From<Behind> for SyncError {
    fn from(behind: Behind) -> SyncError {
        SyncError::Behind(behind)
    }
}

impl From<ListError> for SyncError {
    fn from(error: ListError) -> SyncError {
        match error {
            ListError::Call(status) => SyncError::Call(status),
            ListError::Cut => SyncError::Cut,
        }
    }
}

/// One thing the control role says to a worker, built from the latest records
/// when it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Item {
    WorkerConfig,
    NamespaceConfig(String),
    Pod(String),
    Complete,
    NamespaceRemoved(String),
    PodRemoved(String),
}

impl outbox::Item for Item {
    fn coalesces(&self) -> bool {
        match self {
            Item::WorkerConfig | Item::NamespaceConfig(_) | Item::Pod(_) => true,
            Item::Complete | Item::NamespaceRemoved(_) | Item::PodRemoved(_) => false,
        }
    }
}

/// The item an effect queues for the worker, where it queues one.
fn item(effect: &ControlEffect) -> Option<Item> {
    match effect {
        ControlEffect::SendWorkerConfig => Some(Item::WorkerConfig),
        ControlEffect::SendNamespaceConfig { namespace } => {
            Some(Item::NamespaceConfig(namespace.clone()))
        }
        ControlEffect::SendNamespaceRemoved { namespace } => {
            Some(Item::NamespaceRemoved(namespace.clone()))
        }
        ControlEffect::SendPod { pod_id } => Some(Item::Pod(pod_id.clone())),
        ControlEffect::SendPodRemoved { pod_id } => Some(Item::PodRemoved(pod_id.clone())),
        ControlEffect::PodChanged { .. }
        | ControlEffect::PodRemoved { .. }
        | ControlEffect::AlreadyStarted { .. }
        | ControlEffect::ConfigChanged => None,
    }
}

/// Everything the worker should hold, in the order it is sent, and then each
/// removal that it has not yet answered.
fn full_sync(state: &ControlState) -> Vec<Item> {
    // The worker's config is said also where the records hold none, as the
    // defaults, so a worker never keeps a config that no one asked of these
    // records.
    let mut list = vec![Item::WorkerConfig];
    for (name, namespace) in state.namespaces() {
        if namespace.namespace_config.is_some() {
            list.push(Item::NamespaceConfig(name.clone()));
        }
    }
    list.extend(
        desired_pods(state)
            .into_iter()
            .map(|desired| Item::Pod(desired.pod.id)),
    );
    list.push(Item::Complete);
    list.extend(removing_pods(state).map(|pod_id| Item::PodRemoved(pod_id.to_owned())));
    list
}

/// The configs that what an item names runs under.
fn needs(state: &ControlState, item: &Item) -> Vec<Item> {
    match item {
        Item::Pod(pod_id) => state
            .pod_by_id(pod_id)
            .map(|pod| {
                vec![
                    Item::WorkerConfig,
                    Item::NamespaceConfig(pod.namespace.clone()),
                ]
            })
            .unwrap_or_default(),
        Item::WorkerConfig
        | Item::NamespaceConfig(_)
        | Item::Complete
        | Item::NamespaceRemoved(_)
        | Item::PodRemoved(_) => Vec::new(),
    }
}

/// The generation of the config that an item sends, from the latest records: 0
/// for the worker's defaults, and none for an item that sends no config, or
/// that of a namespace that is gone. A namespace made again under its name
/// starts at the first generation, but each of its pods is made after it, and
/// so is queued behind its config.
fn config_generation(state: &ControlState, item: &Item) -> Option<u64> {
    match item {
        Item::WorkerConfig => Some(state.worker_config().map_or(0, |config| config.generation)),
        Item::NamespaceConfig(namespace) => {
            let config = state.namespace(namespace)?.namespace_config.as_ref()?;
            Some(config.generation)
        }
        Item::Pod(_) | Item::Complete | Item::NamespaceRemoved(_) | Item::PodRemoved(_) => None,
    }
}

/// The statement an item sends the worker: none where what it names is gone, or
/// where a namespace removed is there again.
fn statement(state: &ControlState, item: &Item) -> Option<sync_request::Statement> {
    Some(match item {
        Item::WorkerConfig => {
            // The defaults, where the records hold none.
            let config = state.worker_config().cloned().unwrap_or_default();
            sync_request::Statement::WorkerConfig(fill_worker_config(&config))
        }
        Item::NamespaceConfig(namespace) => {
            let config = state.namespace(namespace)?.namespace_config.as_ref()?;
            sync_request::Statement::NamespaceConfig(fill_namespace_config(config))
        }
        Item::Pod(pod_id) => {
            let desired = desired_pod(state, pod_id)?;
            sync_request::Statement::DesiredPod(DesiredPod {
                pod: Some(desired.pod),
                spec: desired.spec,
            })
        }
        Item::Complete => sync_request::Statement::Complete(Complete {}),
        Item::NamespaceRemoved(namespace) => {
            if state.namespace(namespace).is_some() {
                return None;
            }
            sync_request::Statement::NamespaceRemoved(NamespaceRemoved {
                namespace: namespace.clone(),
            })
        }
        Item::PodRemoved(pod_id) => sync_request::Statement::PodRemoved(PodRemoved {
            pod_id: pod_id.clone(),
        }),
    })
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A version 4 UUID, in its usual form, from the kernel's random bytes.
fn uuid() -> Result<String, Errno> {
    let mut bytes = [0_u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        filled += getrandom(&mut bytes[filled..], GetRandomFlags::empty())?;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

impl Role for ControlRole {
    type Records = Control;

    fn act(&self, effects: &Vec<ControlEffect>) {
        for effect in effects {
            self.act_on(effect);
        }
    }
}

impl ControlRole {
    /// The control role over its open store, which keeps `places`. It spawns
    /// the task that acts on each change.
    pub fn new(
        database: Database<Control>,
        clock: Clock,
        places: Places,
        release: String,
    ) -> ControlRole {
        let (watchers, _) = broadcast::channel(WATCHED);
        ControlRole {
            shared: Arc::new(Shared {
                changes: Changes::new(database),
                clock,
                places,
                release,
                registry: RegistryEnd::default(),
                worker: Sending::new(),
                in_step: watch::Sender::new(false),
                watchers,
                directories_failed: Notify::new(),
            }),
        }
    }

    /// The role's store.
    pub fn database(&self) -> &Database<Control> {
        self.shared.changes.database()
    }

    /// Whether the worker has been told everything it should hold. The first
    /// time it is, the role has taken all of the worker's statuses. A control
    /// store put back from an older copy may be behind its worker until then,
    /// so nothing is to be asked of the role before: no pod started or changed,
    /// no config changed, and nothing swept. The role does not check this
    /// itself. A call taken later, while no stream is open, reaches the worker
    /// at the next full sync.
    pub fn in_step(&self) -> bool {
        *self.shared.in_step.borrow()
    }

    /// Resolves once [`ControlRole::in_step`] is `in_step`: once the worker
    /// has been told everything it should hold, or once the sync stream that
    /// told it has ended.
    pub async fn wait_in_step(&self, in_step: bool) {
        let mut watched = self.shared.in_step.subscribe();
        // The sender is the role's own, so the wait ends only with the role.
        let _ = watched.wait_for(|watched| *watched == in_step).await;
    }

    /// The events of each change stored, from now on.
    pub fn watch(&self) -> broadcast::Receiver<ControlEffect> {
        self.shared.watchers.subscribe()
    }

    fn now(&self) -> Timestamp {
        Timestamp::from(self.shared.clock.now())
    }

    /// Hands the store a change, and waits until it is on disk and acted on, or
    /// refused. It is acted on also where the caller goes away first.
    pub async fn hand(&self, change: ControlChange) -> Outcome<Vec<ControlEffect>, ControlRefusal> {
        self.shared.changes.hand(self, change).await
    }

    /// Changes Pamir's config, with an id the control role makes for each
    /// namespace the change creates.
    pub async fn configure(
        &self,
        mut configuration: Configuration,
    ) -> Result<Outcome<Vec<ControlEffect>, ControlRefusal>, Errno> {
        for namespace in &mut configuration.namespaces {
            let config = namespace.namespace_config.get_or_insert_default();
            if !config.id.is_empty() {
                return Ok(Outcome::Refused(ControlRefusal::SetByPamir {
                    field: "namespace_config.id".to_owned(),
                }));
            }
            config.id = uuid()?;
        }
        Ok(self.hand(ControlChange::Configure(configuration)).await)
    }

    /// Starts a pod, with ids the control role makes for it and its spec.
    pub async fn start(
        &self,
        key: PodKey,
        manager: Manager,
        spec: PodSpec,
    ) -> Result<Outcome<Vec<ControlEffect>, ControlRefusal>, Errno> {
        let change = ControlChange::Start(Start {
            key,
            manager,
            spec,
            pod_id: uuid()?,
            spec_id: uuid()?,
            now: self.now(),
        });
        Ok(self.hand(change).await)
    }

    /// Restarts a pod, with a new spec or as it is.
    pub async fn restart(
        &self,
        key: PodKey,
        spec: Option<PodSpec>,
    ) -> Result<Outcome<Vec<ControlEffect>, ControlRefusal>, Errno> {
        Ok(self
            .hand(ControlChange::Restart {
                key,
                spec,
                spec_id: uuid()?,
            })
            .await)
    }

    /// Makes the namespaces' socket directories from the records, as pamird's
    /// start does and each config change, and then tells the registry of each
    /// namespace, which it serves in the namespace's directory. The directories
    /// are made on the loop, since they are on `/run`, which is in memory, and
    /// nothing there waits on a disk. A failure is logged, and
    /// [`ControlRole::keep_directories`] tries them all again after a wait.
    pub fn make_directories(&self) {
        if !self.try_directories() {
            self.shared.directories_failed.notify_one();
        }
        self.tell_registry();
    }

    /// Makes the namespaces' socket directories, and says whether all of them
    /// are as the records have them.
    fn try_directories(&self) -> bool {
        let snapshot = self.database().snapshot();
        let made = reconcile_namespace_directories(&self.shared.places, snapshot.state());
        if let Err(error) = &made {
            warn!("a namespace's socket directory is not as the config has it: {error}");
        }
        made.is_ok()
    }

    /// Makes the namespaces' socket directories again after one failed, until
    /// all of them are made: after a second, then twice the wait before, up to
    /// a minute. The registry is then told of each namespace again, since it
    /// serves none whose directory is missing.
    pub async fn keep_directories(self) {
        loop {
            self.shared.directories_failed.notified().await;
            let mut backoff = Backoff::new(FIRST_DIRECTORIES_WAIT, LONGEST_DIRECTORIES_WAIT);
            loop {
                sleep(backoff.failed()).await;
                if self.try_directories() {
                    self.tell_registry();
                    break;
                }
            }
        }
    }

    /// Acts on one effect of a stored change.
    fn act_on(&self, effect: &ControlEffect) {
        if let ControlEffect::ConfigChanged = effect {
            self.make_directories();
        }
        self.act_for_registry(effect);
        if let Some(item) = item(effect) {
            self.send(item);
        }
        if let ControlEffect::PodRemoved {
            pod_id, lost: true, ..
        } = effect
        {
            warn!(
                pod_id,
                "the worker lost a pod that does not restart by itself: its records are removed"
            );
        }
        // A change with no watcher has no one to tell.
        let _ = self.shared.watchers.send(effect.clone());
    }

    /// Queues an item for the worker, while a stream is open. A worker that
    /// is not connected is told everything at the next full sync.
    fn send(&self, item: Item) {
        self.shared.worker.push(item);
    }

    /// Runs the sync stream with a worker: asks what it is, takes the status of
    /// everything it has, applies the one rule for what it lost, tells it
    /// everything it should hold, and then keeps it in step until the stream
    /// ends. Nothing goes down before the full list: what the statuses and the
    /// rule change is in the list, which sends the configs before the pods.
    pub async fn sync(&self, mut client: WorkerServiceClient<Connection>) -> Result<(), SyncError> {
        let worker = client
            .get_worker(GetWorkerRequest {
                release: self.shared.release.clone(),
                schema_hash: SCHEMA_HASH.to_vec(),
            })
            .await?
            .into_inner();
        if worker.schema_hash != SCHEMA_HASH {
            return Err(SyncError::Schema {
                release: worker.release,
            });
        }
        self.hold_store(&worker.content_directory, &worker.snapshots_directory)
            .map_err(|error| SyncError::RegistrySocket {
                path: self.shared.places.registry_socket.clone(),
                error,
            })?;
        let (requests, outgoing) = mpsc::channel(STREAM_BUFFER);
        let mut incoming = client
            .sync(ReceiverStream::new(outgoing))
            .await?
            .into_inner();
        // The worker's statuses are taken as one change. A change that is not
        // stored ends the sync stream, and the resync after it says everything
        // again.
        let statuses = self.all_statuses(&mut incoming).await?;
        if let Outcome::NotStored(not_stored) =
            self.hand(ControlChange::TakeAllStatuses(statuses)).await
        {
            return Err(SyncError::NotStored(not_stored));
        }
        // The list is queued from a snapshot, and each change stored from
        // here on is queued after it, with no wait between, so the worker
        // hears of a pod only after the configs its pod needs.
        let outbox = {
            let snapshot = self.database().snapshot();
            self.shared.worker.open(full_sync(snapshot.state()))
        };
        self.shared.in_step.send_replace(true);
        // Each item is sent as the latest records give it.
        let mut told = Told::new();
        let requests_of = |item: Item| {
            let snapshot = self.database().snapshot();
            let state = snapshot.state();
            if let Item::NamespaceRemoved(namespace) = &item {
                told.forget(&Item::NamespaceConfig(namespace.clone()));
            }
            told.statements(
                item.clone(),
                needs(state, &item),
                |config| config_generation(state, config),
                |item| statement(state, item),
            )
            .into_iter()
            .map(|statement| SyncRequest {
                statement: Some(statement),
            })
        };
        let ended = outbox
            .keep(&requests, requests_of, self.take_changes(&mut incoming))
            .await;
        drop(outbox);
        self.shared.in_step.send_replace(false);
        ended
    }

    /// Takes each change that the worker says after its list, until the stream
    /// ends or a change is not stored.
    async fn take_changes(&self, incoming: &mut Streaming<SyncResponse>) -> Result<(), SyncError> {
        let (steps, answers) = answers();
        let reading = async {
            // The follower ends once the reader drops its end.
            let steps = steps;
            while let Some(response) = incoming.message().await? {
                // Once a change is not stored, the follower takes no more, and
                // the stream is about to end. A change handed until then does
                // no harm, since the resync says everything again.
                if let Some(change) = self.taken(response.statement) {
                    let _ = steps.send(self.shared.changes.hand(self, change)).await;
                }
            }
            Ok(())
        };
        let reading = pin!(reading);
        let mut following = pin!(follow::<Control>(answers));
        // The follower ends before the reader only after a failure, and the
        // reader is then dropped.
        select! {
            read = reading => {
                let followed = following.await;
                read.and(followed.map_err(SyncError::NotStored))
            }
            followed = &mut following => followed.map_err(SyncError::NotStored),
        }
    }

    /// All of the worker's statuses, up to their `Complete`. Nothing is taken
    /// of a stream that ends before then.
    async fn all_statuses(
        &self,
        incoming: &mut Streaming<SyncResponse>,
    ) -> Result<AllStatuses, SyncError> {
        let mut statuses = AllStatuses {
            worker: None,
            namespaces: Vec::new(),
            pods: Vec::new(),
        };
        full_list(incoming, |response| {
            match response.statement {
                Some(sync_response::Statement::Complete(_)) => return ControlFlow::Break(()),
                Some(sync_response::Statement::WorkerStatus(status)) => {
                    statuses.worker = Some(status);
                }
                Some(sync_response::Statement::NamespaceStatus(status)) => {
                    statuses.namespaces.push(status);
                }
                Some(sync_response::Statement::PodStatus(status)) => statuses.pods.push(status),
                // The worker queues a removal only after it has sent all of its
                // statuses.
                Some(sync_response::Statement::PodGone(_)) | None => {}
            }
            ControlFlow::Continue(())
        })
        .await?;
        Ok(statuses)
    }

    /// The change of one thing a worker said.
    fn taken(&self, statement: Option<sync_response::Statement>) -> Option<ControlChange> {
        Some(match statement {
            Some(sync_response::Statement::WorkerStatus(status)) => {
                ControlChange::TakeWorkerStatus(status)
            }
            Some(sync_response::Statement::NamespaceStatus(status)) => {
                ControlChange::TakeNamespaceStatus(status)
            }
            Some(sync_response::Statement::PodStatus(status)) => {
                ControlChange::TakePodStatus(status)
            }
            Some(sync_response::Statement::PodGone(gone)) => ControlChange::TakeAbsence {
                pod_id: gone.pod_id,
            },
            Some(sync_response::Statement::Complete(_)) | None => return None,
        })
    }

    /// The retention sweep: removes each pod that is over once its namespace's
    /// time is up, until the store ends.
    pub async fn sweep_pods(self) {
        self.shared
            .changes
            .sweep(&self, self.shared.clock, |state| {
                let (key, due) = next_removal(state)?;
                let change = ControlChange::Remove {
                    key,
                    by: Removal::Retention,
                };
                Some((change, SystemTime::try_from(due).unwrap_or(UNIX_EPOCH)))
            })
            .await;
    }
}
