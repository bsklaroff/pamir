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
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use pamir_database::{Changes, Database, NotStored, Outcome, Role, answers, follow};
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
    Connection, REVISION,
    outbox::{self, Outbox},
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

use crate::files::{
    Places, Store, reconcile_namespace_directories, write_registry_machine,
    write_registry_namespaces,
};

/// The first wait before the control role writes its files again, after a
/// write failed.
const FIRST_FILES_WAIT: Duration = Duration::from_secs(1);

/// The longest wait before the control role writes its files again.
const LONGEST_FILES_WAIT: Duration = Duration::from_secs(60);

/// The events a watcher may fall behind by before it misses some.
const WATCHED: usize = 1024;

/// The control role: its records, the worker it keeps in step, and the
/// files it keeps beside them.
#[derive(Clone)]
pub struct ControlRole {
    shared: Arc<Shared>,
}

struct Shared {
    changes: Changes<ControlRole>,
    clock: Clock,
    places: Places,
    release: String,
    /// Where the worker says containerd keeps its store.
    store: Mutex<Option<Store>>,
    /// The stream to the worker, while one is open.
    worker: Mutex<Option<Arc<Outbox<Item>>>>,
    /// Whether everything the worker should hold is on its way to it.
    in_step: watch::Sender<bool>,
    watchers: broadcast::Sender<ControlEffect>,
    /// Told when a write of the control role's files failed, for the task
    /// that writes them again.
    files_failed: Notify,
}

/// The reason the sync stream with a worker ended.
#[derive(Debug)]
pub enum SyncError {
    /// A call failed, or the stream broke.
    Call(Status),
    /// The worker speaks another revision of the worker API.
    Revision { worker: u32 },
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
            SyncError::Revision { worker } => write!(
                formatter,
                "the worker speaks revision {worker} of the worker API, and this pamird \
                 {REVISION}"
            ),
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

/// How many messages a stream to the worker holds before a reader that falls
/// behind takes them. The rest waits in the outbox.
const STREAM_BUFFER: usize = 16;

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

/// The configs a stream has told its worker, by their generations.
#[derive(Default)]
struct Told {
    /// The generation of the worker's config, 0 for the defaults.
    worker_config: Option<u64>,
    /// The generation of each namespace's config, by the namespace.
    namespace_configs: BTreeMap<String, u64>,
}

impl Told {
    /// The worker's config, with the defaults where the records hold none.
    fn worker_config(&mut self, state: &ControlState) -> sync_request::Statement {
        let config = state.worker_config().cloned().unwrap_or_default();
        self.worker_config = Some(config.generation);
        sync_request::Statement::WorkerConfig(fill_worker_config(&config))
    }

    /// The config of `namespace`, or nothing where the namespace is gone.
    fn namespace_config(
        &mut self,
        state: &ControlState,
        namespace: &str,
    ) -> Option<sync_request::Statement> {
        let config = state.namespace(namespace)?.namespace_config.as_ref()?;
        self.namespace_configs
            .insert(namespace.to_owned(), config.generation);
        Some(sync_request::Statement::NamespaceConfig(
            fill_namespace_config(config),
        ))
    }

    /// The configs a pod of `namespace` runs under that the worker was not
    /// told as the records hold them now.
    fn untold(&mut self, state: &ControlState, namespace: &str) -> Vec<sync_request::Statement> {
        let mut untold = Vec::new();
        let generation = state.worker_config().map_or(0, |config| config.generation);
        if self.worker_config != Some(generation) {
            untold.push(self.worker_config(state));
        }
        let held = state
            .namespace(namespace)
            .and_then(|namespace| namespace.namespace_config.as_ref())
            .map(|config| config.generation);
        if self.namespace_configs.get(namespace).copied() != held {
            untold.extend(self.namespace_config(state, namespace));
        }
        untold
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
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
    /// The control role over its open store, which writes its files in
    /// `places`. It spawns the task that acts on each change.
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
                store: Mutex::new(None),
                worker: Mutex::new(None),
                in_step: watch::Sender::new(false),
                watchers,
                files_failed: Notify::new(),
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

    /// Writes the registry's files and the namespaces' socket directories
    /// from the records, as pamird's start does and each config change. They
    /// are written on the loop, since they are a few small files on `/run`,
    /// which is in memory, and no write there waits on a disk. A write that
    /// fails is logged, and [`ControlRole::keep_files`] writes them all again
    /// after a wait.
    pub fn write_config_files(&self) {
        if !self.write_files() {
            self.shared.files_failed.notify_one();
        }
    }

    /// Writes the control role's files from the records, and says whether
    /// all of them were written.
    fn write_files(&self) -> bool {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        let mut written = true;
        if let Err(error) = reconcile_namespace_directories(&self.shared.places, state) {
            warn!("a namespace's socket directory is not as the config has it: {error}");
            written = false;
        }
        if let Err(error) = write_registry_namespaces(&self.shared.places, state) {
            warn!("a namespace's file for the registry is not written: {error}");
            written = false;
        }
        if let Some(store) = lock(&self.shared.store).clone()
            && !store.content_directory.is_empty()
        {
            let reserve = state
                .worker_config()
                .map(fill_worker_config)
                .unwrap_or_else(|| fill_worker_config(&Default::default()))
                .store_reserve_bytes
                .unwrap_or_default();
            if let Err(error) = write_registry_machine(&self.shared.places, reserve, &store) {
                warn!("the registry's machine file is not written: {error}");
                written = false;
            }
        }
        written
    }

    /// Writes the control role's files again after a write of them failed,
    /// until all of them are written: after a second, then twice the wait
    /// before, up to a minute. The registry reads them, so a failure is not
    /// left until the next config change.
    pub async fn keep_files(self) {
        loop {
            self.shared.files_failed.notified().await;
            let mut backoff = Backoff::new(FIRST_FILES_WAIT, LONGEST_FILES_WAIT);
            loop {
                sleep(backoff.failed()).await;
                if self.write_files() {
                    break;
                }
            }
        }
    }

    /// Acts on one effect of a stored change.
    fn act_on(&self, effect: &ControlEffect) {
        if let ControlEffect::ConfigChanged = effect {
            self.write_config_files();
        }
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

    /// The statements an item sends the worker, from the latest records: none
    /// where what it names is gone, or where a namespace removed is there
    /// again. A pod may be built from records newer than a config still
    /// queued behind it, so the configs it runs under go ahead of it where the
    /// stream has not `told` them.
    fn statements(&self, item: Item, told: &mut Told) -> Vec<sync_request::Statement> {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        match item {
            Item::WorkerConfig => vec![told.worker_config(state)],
            Item::NamespaceConfig(namespace) => told
                .namespace_config(state, &namespace)
                .into_iter()
                .collect(),
            Item::Pod(pod_id) => {
                let Some(desired) = desired_pod(state, &pod_id) else {
                    return Vec::new();
                };
                let mut statements = told.untold(state, &desired.pod.namespace);
                statements.push(sync_request::Statement::DesiredPod(DesiredPod {
                    pod: Some(desired.pod),
                    spec: desired.spec,
                }));
                statements
            }
            Item::Complete => vec![sync_request::Statement::Complete(Complete {})],
            Item::NamespaceRemoved(namespace) => {
                if state.namespace(&namespace).is_some() {
                    return Vec::new();
                }
                vec![sync_request::Statement::NamespaceRemoved(
                    NamespaceRemoved { namespace },
                )]
            }
            Item::PodRemoved(pod_id) => {
                vec![sync_request::Statement::PodRemoved(PodRemoved { pod_id })]
            }
        }
    }

    /// Queues an item for the worker, while a stream is open. A worker that
    /// is not connected is told everything at the next full sync.
    fn send(&self, item: Item) {
        if let Some(outbox) = lock(&self.shared.worker).as_ref() {
            outbox.push(item);
        }
    }

    /// Sends what the outbox holds, each item as the latest records give it,
    /// until the worker's end of the stream is gone.
    async fn deliver(&self, outbox: &Outbox<Item>, requests: mpsc::Sender<SyncRequest>) {
        let mut told = Told::default();
        while let Some(Ok(item)) = outbox.next().await {
            for statement in self.statements(item, &mut told) {
                let request = SyncRequest {
                    statement: Some(statement),
                };
                if requests.send(request).await.is_err() {
                    return;
                }
            }
        }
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
                revision: REVISION,
            })
            .await?
            .into_inner();
        if worker.revision != REVISION {
            return Err(SyncError::Revision {
                worker: worker.revision,
            });
        }
        *lock(&self.shared.store) = Some(Store {
            content_directory: worker.content_directory,
            snapshots_directory: worker.snapshots_directory,
        });
        self.write_config_files();
        let outbox = Arc::new(Outbox::new());
        let (requests, outgoing) = mpsc::channel(STREAM_BUFFER);
        let mut incoming = client
            .sync(ReceiverStream::new(outgoing))
            .await?
            .into_inner();
        let mut keeping = pin!(self.keep_in_step(&mut incoming, &outbox));
        // The stream ends with what keeps the worker in step. A delivery that
        // ends first found the stream gone, which the keeping sees too.
        let ended = select! {
            ended = &mut keeping => ended,
            () = self.deliver(&outbox, requests) => keeping.await,
        };
        *lock(&self.shared.worker) = None;
        self.shared.in_step.send_replace(false);
        ended
    }

    /// Takes all of the worker's statuses as one change, sends everything the
    /// worker should hold, and then keeps the worker in step until the stream
    /// ends. A change that is not stored ends the sync stream, and the resync
    /// after it says everything again.
    async fn keep_in_step(
        &self,
        incoming: &mut Streaming<SyncResponse>,
        outbox: &Arc<Outbox<Item>>,
    ) -> Result<(), SyncError> {
        let statuses = self.all_statuses(incoming).await?;
        if let Outcome::NotStored(not_stored) =
            self.hand(ControlChange::TakeAllStatuses(statuses)).await
        {
            return Err(SyncError::NotStored(not_stored));
        }
        // The list is queued from a snapshot, and each change stored from
        // here on is queued after it, with no wait between, so the worker
        // hears of a pod only after the configs its pod needs.
        {
            let snapshot = self.database().snapshot();
            let state = snapshot.state();
            // A full sync says the worker's config too, the defaults where
            // the records hold none, so a worker never keeps a config that
            // no one asked of these records.
            outbox.push(Item::WorkerConfig);
            for (name, namespace) in state.namespaces() {
                if namespace.namespace_config.is_some() {
                    outbox.push(Item::NamespaceConfig(name.clone()));
                }
            }
            for desired in desired_pods(state) {
                outbox.push(Item::Pod(desired.pod.id));
            }
            outbox.push(Item::Complete);
            for pod_id in removing_pods(state) {
                outbox.push(Item::PodRemoved(pod_id.to_owned()));
            }
            *lock(&self.shared.worker) = Some(Arc::clone(outbox));
        }
        self.shared.in_step.send_replace(true);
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
        while let Some(response) = incoming.message().await? {
            match response.statement {
                Some(sync_response::Statement::Complete(_)) => {
                    return Ok(statuses);
                }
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
        }
        Err(SyncError::Cut)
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
