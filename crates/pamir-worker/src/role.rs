//! The worker role's handle on its records, and the worker API it serves the
//! control role. Every change is acted on once it is on disk, by what it
//! says: a status to send, a run's output to remove, or a step for the pod
//! runner, which takes them from the queue the role was made with.
//! [`WorkerRole::hand`] waits for one change. A stream from the control role
//! hands its opening list as one change, and then each change as it reads it,
//! and acts on the answers in order, so the changes share commits.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::ControlFlow,
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
    vec::IntoIter,
};

use pamir_database::{Answer, Changes, Database, Outcome, Records, Role, answers, follow};
use pamir_grpc_transport::{
    outbox::{self, Outbox},
    sync::{STREAM_BUFFER, deliver, full_list},
};
use pamir_identifiers::{Run, RunNumber};
use pamir_records::{
    shared::schema::{UnboundPort, WorkerStatus},
    worker::{
        AllDesired, Asked, Effect, RunStart, Worker, WorkerChange, WorkerRefusal, namespace_status,
        next_run_removal, pod_status, run_due, worker_status,
    },
};
use pamir_service_lifecycle::{Clock, JobThread, Jobs, Threads};
use pamir_worker_api::{
    SCHEMA_HASH,
    schema::{
        Complete, DesiredPod, GetWorkerRequest, GetWorkerResponse, ListPodRunsRequest,
        ListPodRunsResponse, PodGone, SyncRequest, SyncResponse, list_pod_runs_response,
        sync_request, sync_response, worker_service_server::WorkerService,
    },
};
use prost_types::Timestamp;
use tokio::{
    select, spawn,
    sync::{mpsc, oneshot},
};
use tokio_stream::{Iter, iter, wrappers::ReceiverStream};
use tonic::{Request, Response, Status, Streaming};
use tracing::{error, warn};

use crate::{
    output::{named, remove_output, remove_stray_output},
    relay::RelayEnd,
};

/// What `GetWorker` says of the worker and its machine, read once when
/// pamird starts.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// The release of pamird.
    pub release: String,
    /// The version of the wire format the worker's netshim uses.
    pub netshim_wire_format: u32,
    /// Whether the worker holds a runc container to its root's size.
    pub enforces_runc_root_size: bool,
    /// The machine's memory, in bytes.
    pub memory_bytes: u64,
    /// The machine's swap, in bytes.
    pub swap_bytes: u64,
    /// Where containerd keeps its content.
    pub content_directory: String,
    /// Where containerd keeps its snapshots.
    pub snapshots_directory: String,
}

/// The facts of a pod's run that are held in memory alone: what the pod runner
/// says of it, and the relay. A status of the pod carries them while the run is
/// the pod's latest.
#[derive(Clone, Debug, PartialEq)]
struct RunMemory {
    run: u64,
    waiting_until: Option<Timestamp>,
    relay_failure: Option<String>,
}

/// The relay's answer about the published ports.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RelayAnswer {
    /// The generation of the worker's config that it answers.
    pub(crate) generation: u64,
    /// The ports that it could not bind.
    pub(crate) unbound: Vec<UnboundPort>,
}

/// The worker role: its records, and what it acts on.
#[derive(Clone)]
pub struct WorkerRole {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct Shared {
    changes: Changes<WorkerRole>,
    pub(crate) facts: Facts,
    clock: Clock,
    /// The directory of the runs' output.
    logs: PathBuf,
    /// The thread that removes a run's output, which waits on the disk.
    files: JobThread<FileJob>,
    pod_runner: mpsc::UnboundedSender<Effect>,
    /// The outbox of the control role's open stream, if one is open.
    stream: Mutex<Option<OpenStream>>,
    /// The facts held in memory of a run of each pod, by the pod's id.
    memory: Mutex<BTreeMap<String, RunMemory>>,
    /// The relay's latest answer, which may be to an earlier config.
    relay_answer: Mutex<Option<RelayAnswer>>,
    pub(crate) relay: RelayEnd,
}

/// The one sync stream that the worker takes changes from.
struct OpenStream {
    outbox: Arc<Outbox<Item>>,
    /// Dropped with the stream, which ends the stream's reader where a later
    /// stream takes its place.
    _reader: oneshot::Sender<()>,
}

impl Role for WorkerRole {
    type Records = Worker;

    fn act(&self, effects: &Vec<Effect>) {
        for effect in effects {
            self.act_for_relay(effect);
            match effect {
                Effect::PodChanged { pod_id } => self.send(Item::Pod(pod_id.clone())),
                Effect::PodGone { pod_id } => {
                    lock(&self.shared.memory).remove(pod_id);
                    self.send(Item::PodGone(pod_id.clone()));
                }
                Effect::PodRefused { pod_id, message } => {
                    error!(
                        pod_id,
                        "a pod the control role asked for is refused: {message}"
                    );
                }
                Effect::RunRemoved {
                    namespace,
                    pod,
                    run,
                } => self.remove_output(namespace, pod, *run),
                // The second match sends the namespace's status, and the
                // pod runner reads a run's block from the run's record.
                Effect::NamespaceStatusChanged { .. } => {}
                Effect::StartRun { .. }
                | Effect::StopRun { .. }
                | Effect::RemovePod { .. }
                | Effect::RunDue { .. }
                | Effect::BlockEmptied { .. }
                | Effect::WorkerConfigChanged
                | Effect::NamespaceConfigChanged { .. }
                | Effect::NamespaceConfigDropped { .. } => {
                    // The pod runner has ended once the role is ending, and a
                    // step it would have taken is taken again at the next
                    // start, from the records.
                    let _ = self.shared.pod_runner.send(effect.clone());
                }
            }
            match effect {
                Effect::WorkerConfigChanged => self.send(Item::WorkerStatus),
                Effect::NamespaceConfigChanged { namespace }
                | Effect::NamespaceStatusChanged { namespace } => {
                    self.send(Item::NamespaceStatus(namespace.clone()));
                }
                Effect::PodChanged { .. }
                | Effect::PodGone { .. }
                | Effect::PodRefused { .. }
                | Effect::RunRemoved { .. }
                | Effect::StartRun { .. }
                | Effect::StopRun { .. }
                | Effect::RemovePod { .. }
                | Effect::RunDue { .. }
                | Effect::BlockEmptied { .. }
                | Effect::NamespaceConfigDropped { .. } => {}
            }
        }
    }
}

impl WorkerRole {
    /// The worker role over its open store, and the queue of what the pod
    /// runner is to do, in the order the stored changes said. It starts a
    /// thread, `worker-files`, that removes each removed run's output: an
    /// unlink on the disk of `logs` can wait for seconds while an image unpacks
    /// onto it, and the loop never waits on the disk. It spawns the task that
    /// acts on each change.
    pub fn new(
        threads: &impl Threads,
        database: Database<Worker>,
        facts: Facts,
        clock: Clock,
        logs: PathBuf,
    ) -> io::Result<(WorkerRole, mpsc::UnboundedReceiver<Effect>)> {
        let files = threads.start_thread("worker-files", |jobs: Jobs<FileJob>| {
            for job in jobs {
                match job {
                    FileJob::RemoveOutput(directory) => {
                        if let Err(error) = remove_output(&directory) {
                            warn!(
                                directory = %directory.display(),
                                "the output of a removed run is left: {error}"
                            );
                        }
                    }
                    FileJob::RemoveStrayOutput { logs, kept } => {
                        if let Err(error) = remove_stray_output(&logs, &kept) {
                            warn!(
                                directory = %logs.display(),
                                "output that no run names is left: {error}"
                            );
                        }
                    }
                    FileJob::Done(done) => {
                        // A caller that stopped waiting has no one to tell.
                        let _ = done.send(());
                    }
                }
            }
        })?;
        let (pod_runner, steps) = mpsc::unbounded_channel();
        Ok((
            WorkerRole {
                shared: Arc::new(Shared {
                    changes: Changes::new(database),
                    facts,
                    clock,
                    logs,
                    files,
                    pod_runner,
                    stream: Mutex::new(None),
                    memory: Mutex::new(BTreeMap::new()),
                    relay_answer: Mutex::new(None),
                    relay: RelayEnd::default(),
                }),
            },
            steps,
        ))
    }

    /// The role's store.
    pub fn database(&self) -> &Database<Worker> {
        self.shared.changes.database()
    }

    /// The time now, by the role's clock.
    pub fn now(&self) -> Timestamp {
        Timestamp::from(self.shared.clock.now())
    }

    /// Hands the store a change, and waits until it is on disk and acted on, or
    /// refused. It is acted on also where the caller goes away first.
    pub async fn hand(&self, change: WorkerChange) -> Outcome<Vec<Effect>, WorkerRefusal> {
        self.shared.changes.hand(self, change).await
    }

    /// Records until when a run's pod waits before the next one, as the pod
    /// runner says it.
    pub fn set_waiting(&self, run: u64, until: Option<Timestamp>) {
        self.remember(run, |memory| memory.waiting_until = until);
    }

    /// Records the relay's reason for no longer carrying a run, or that it has
    /// none.
    pub(crate) fn set_relay_failure(&self, run: u64, reason: Option<String>) {
        self.remember(run, |memory| {
            memory.relay_failure = reason;
        });
    }

    /// Changes what is held in memory of a run, and sends its pod's status
    /// again where that changed. A status shows a pod's latest run alone, so
    /// what is said of an earlier one, or of a pod that is gone, is dropped.
    fn remember(&self, run: u64, change: impl FnOnce(&mut RunMemory)) {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        let Some(pod) = state
            .run(run)
            .and_then(|run| state.pod(&run.pod_id))
            .filter(|pod| {
                state
                    .latest_run(&pod.id)
                    .is_some_and(|latest| latest.number == run)
            })
        else {
            return;
        };
        let mut memories = lock(&self.shared.memory);
        let held = memories.get(&pod.id).filter(|memory| memory.run == run);
        let before = held.cloned().unwrap_or(RunMemory {
            run,
            waiting_until: None,
            relay_failure: None,
        });
        let mut memory = before.clone();
        change(&mut memory);
        if memory != before {
            memories.insert(pod.id.clone(), memory);
            drop(memories);
            self.send(Item::Pod(pod.id.clone()));
        }
    }

    /// Removes the output that no run in the records names. pamird's start waits
    /// for it before any run begins, since the output of a new run could have
    /// the name of a run that the worker's store has lost.
    pub async fn remove_stray_output(&self) {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        let kept = state
            .runs()
            .values()
            .filter_map(|run| {
                let pod = state.pod(&run.pod_id)?;
                named(&pod.namespace, &pod.name, RunNumber::new(run.number))
            })
            .collect();
        let logs = self.shared.logs.clone();
        // A thread that ended is told of nothing more, since pamird is ending.
        let _ = self
            .shared
            .files
            .hand(FileJob::RemoveStrayOutput { logs, kept });
        self.files_done().await;
    }

    /// Resolves once the file thread has done every job handed to it before:
    /// each run's output that a stored change removed is gone by then.
    pub async fn files_done(&self) {
        let (done, answered) = oneshot::channel();
        if self.shared.files.hand(FileJob::Done(done)).is_ok() {
            // A thread that ended has done every job it took.
            let _ = answered.await;
        }
    }

    /// Records the relay's latest answer about the published ports, or that it
    /// has given none, and sends the worker's status again where that changed.
    pub(crate) fn set_relay_answer(&self, answer: Option<RelayAnswer>) {
        let mut held = lock(&self.shared.relay_answer);
        if *held != answer {
            *held = answer;
            drop(held);
            self.send(Item::WorkerStatus);
        }
    }

    /// Hands the file thread a run's output to remove, which only the run's
    /// record named.
    fn remove_output(&self, namespace: &str, pod: &str, run: u64) {
        let Some(run) = named(namespace, pod, RunNumber::new(run)) else {
            warn!(namespace, pod, run, "a removed run's names are not names");
            return;
        };
        let directory = self.shared.logs.join(run.to_string());
        if self
            .shared
            .files
            .hand(FileJob::RemoveOutput(directory))
            .is_err()
        {
            warn!(%run, "the output of a removed run is left, since pamird is ending");
        }
    }

    /// Sends an item on the open stream, if one is open.
    fn send(&self, item: Item) {
        if let Some(stream) = lock(&self.shared.stream).as_ref() {
            stream.outbox.push(item);
        }
    }

    /// The item's message, from the latest records, or nothing where what it
    /// names is gone.
    fn message(&self, item: Item) -> Option<sync_response::Statement> {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        Some(match item {
            Item::WorkerStatus => {
                let status = worker_status(state);
                // The answer to an earlier config is no answer to this one.
                let answer = lock(&self.shared.relay_answer)
                    .clone()
                    .filter(|answer| answer.generation == status.generation);
                sync_response::Statement::WorkerStatus(WorkerStatus {
                    ports_answered: answer.is_some(),
                    unbound_ports: answer.map(|answer| answer.unbound).unwrap_or_default(),
                    ..status
                })
            }
            Item::NamespaceStatus(namespace) => {
                sync_response::Statement::NamespaceStatus(namespace_status(state, &namespace)?)
            }
            Item::Pod(pod_id) => {
                // A new run may have begun since the pod runner spoke of the
                // last one, and a pod waits only while it is due another.
                let latest = state.latest_run(&pod_id);
                let memory = lock(&self.shared.memory)
                    .get(&pod_id)
                    .filter(|memory| latest.is_some_and(|run| run.number == memory.run))
                    .cloned();
                let (waiting_until, relay_failure) = memory
                    .map(|memory| (memory.waiting_until, memory.relay_failure))
                    .unwrap_or_default();
                sync_response::Statement::PodStatus(pod_status(
                    state,
                    &pod_id,
                    waiting_until
                        .filter(|_| state.pod(&pod_id).is_some_and(|pod| run_due(state, pod))),
                    relay_failure,
                )?)
            }
            Item::Complete => sync_response::Statement::Complete(Complete {}),
            Item::PodGone(pod_id) => sync_response::Statement::PodGone(PodGone { pod_id }),
        })
    }

    /// The retention sweep: removes each ended run once its time is up, and
    /// its output with it, until the store ends.
    pub async fn sweep_runs(self) {
        self.shared
            .changes
            .sweep(&self, self.shared.clock, |state| {
                let (run, due) = next_run_removal(state)?;
                let due = SystemTime::try_from(due).unwrap_or(UNIX_EPOCH);
                Some((WorkerChange::RemoveRun { run }, due))
            })
            .await;
    }

    /// The values that a run takes that begins now.
    fn start(&self) -> RunStart {
        RunStart {
            now: self.now(),
            netshim_wire_format: self.shared.facts.netshim_wire_format,
        }
    }

    /// Takes what a stream from the control role says, until it ends. Each
    /// change is handed as its statement is read, without waiting for the
    /// change before it, so the changes share commits, up to the bound of
    /// [`answers`]. A change that is not stored ends the stream with an error,
    /// and pamird resyncs, and the control role says everything once more.
    ///
    /// Once a later stream takes this one's place, `replaced` resolves, and
    /// nothing more is read: what is still on its way on this stream is older
    /// than what the later one says, and may not undo it.
    async fn receive(
        &self,
        incoming: Streaming<SyncRequest>,
        outbox: Arc<Outbox<Item>>,
        replaced: oneshot::Receiver<()>,
    ) {
        let (steps, answers) = answers();
        let reading = pin!(self.read(incoming, steps));
        let mut following = pin!(follow(answers));
        // The follower ends before the reader only after a failure, and the
        // reader is then dropped. Being replaced is looked at first, so
        // nothing is read after it.
        let followed = select! {
            biased;
            _ = replaced => {
                outbox.close();
                return;
            }
            () = reading => following.await,
            followed = &mut following => followed,
        };
        match followed {
            Ok(()) => outbox.close(),
            Err(not_stored) => outbox.fail(Status::unavailable(format!(
                "the worker could not store a change: {not_stored:?}"
            ))),
        }
        let mut stream = lock(&self.shared.stream);
        if stream
            .as_ref()
            .is_some_and(|open| Arc::ptr_eq(&open.outbox, &outbox))
        {
            *stream = None;
        }
    }

    /// Reads each statement of a stream, and hands its changes. The list
    /// that the stream opens with, up to its `Complete`, is handed as one
    /// change. The control role sends no removal before the list ends.
    async fn read(
        &self,
        mut incoming: Streaming<SyncRequest>,
        answers: mpsc::Sender<Answer<Worker>>,
    ) {
        let mut all_desired = AllDesired {
            worker_config: None,
            namespace_configs: Vec::new(),
            pods: Vec::new(),
            start: self.start(),
        };
        let listed = full_list(&mut incoming, |request| {
            match request.statement {
                Some(sync_request::Statement::WorkerConfig(config)) => {
                    all_desired.worker_config = Some(config);
                }
                Some(sync_request::Statement::NamespaceConfig(config)) => {
                    all_desired.namespace_configs.push(config);
                }
                Some(sync_request::Statement::DesiredPod(desired)) => {
                    all_desired.pods.extend(asked(desired));
                }
                Some(sync_request::Statement::Complete(_)) => return ControlFlow::Break(()),
                Some(
                    sync_request::Statement::NamespaceRemoved(_)
                    | sync_request::Statement::PodRemoved(_),
                )
                | None => warn!("a statement in the control role's list names nothing to have"),
            }
            ControlFlow::Continue(())
        })
        .await;
        if listed.is_err() {
            return;
        }
        // Once a change is not stored, the follower takes no more, and the
        // stream is about to end. A change handed until then does no harm,
        // since the resync says everything again. One decided without the
        // change that was not stored may be refused, and is then still asked
        // for.
        let hand = async |change| {
            let _ = answers.send(self.shared.changes.hand(self, change)).await;
        };
        all_desired.start = self.start();
        hand(WorkerChange::TakeAllDesired(all_desired)).await;
        while let Ok(Some(request)) = incoming.message().await {
            let change = match request.statement {
                Some(sync_request::Statement::WorkerConfig(config)) => {
                    WorkerChange::HoldWorkerConfig(config)
                }
                Some(sync_request::Statement::NamespaceConfig(config)) => {
                    WorkerChange::HoldNamespaceConfig(config)
                }
                Some(sync_request::Statement::DesiredPod(desired)) => {
                    let Some(Asked { pod, spec }) = asked(desired) else {
                        continue;
                    };
                    WorkerChange::Desire {
                        pod,
                        spec,
                        start: self.start(),
                    }
                }
                Some(sync_request::Statement::NamespaceRemoved(removed)) => {
                    WorkerChange::DropNamespaceConfig {
                        namespace: removed.namespace,
                    }
                }
                Some(sync_request::Statement::PodRemoved(removed)) => WorkerChange::Release {
                    pod_id: removed.pod_id,
                },
                Some(sync_request::Statement::Complete(_)) => continue,
                None => {
                    warn!("a statement from the control role says nothing");
                    continue;
                }
            };
            hand(change).await;
        }
    }

    /// Sends what the outbox holds, each item as the latest records give it,
    /// until the outbox is closed and empty or the reader is gone.
    async fn deliver(
        &self,
        outbox: Arc<Outbox<Item>>,
        responses: mpsc::Sender<Result<SyncResponse, Status>>,
    ) {
        let delivered = deliver(&outbox, &responses, |item| {
            self.message(item).map(|statement| {
                Ok(SyncResponse {
                    statement: Some(statement),
                })
            })
        })
        .await;
        if let Err(failure) = delivered {
            // A reader that is gone needs no reason.
            let _ = responses.send(Err(failure)).await;
        }
    }
}

/// The pod that a statement of the control role asks for, where it names one.
fn asked(desired: DesiredPod) -> Option<Asked> {
    let Some(pod) = desired.pod else {
        warn!("a pod asked for by the control role has no pod");
        return None;
    };
    Some(Asked {
        pod,
        spec: desired.spec,
    })
}

/// A job of the worker role's file thread.
enum FileJob {
    /// Removes the directory of a run's output.
    RemoveOutput(PathBuf),
    /// Removes the output under `logs` of each run that is not in `kept`.
    RemoveStrayOutput { logs: PathBuf, kept: BTreeSet<Run> },
    /// Answers once every job handed before it is done.
    Done(oneshot::Sender<()>),
}

/// One thing a stream says, built from the records when it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Item {
    WorkerStatus,
    NamespaceStatus(String),
    Pod(String),
    Complete,
    PodGone(String),
}

impl outbox::Item for Item {
    fn coalesces(&self) -> bool {
        match self {
            Item::WorkerStatus | Item::NamespaceStatus(_) | Item::Pod(_) => true,
            Item::Complete | Item::PodGone(_) => false,
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[tonic::async_trait]
impl WorkerService for WorkerRole {
    async fn get_worker(
        &self,
        _request: Request<GetWorkerRequest>,
    ) -> Result<Response<GetWorkerResponse>, Status> {
        let facts = &self.shared.facts;
        Ok(Response::new(GetWorkerResponse {
            release: facts.release.clone(),
            schema_hash: SCHEMA_HASH.to_vec(),
            records_version: u32::try_from(Worker::MIGRATIONS.len()).unwrap_or(u32::MAX),
            netshim_wire_format: facts.netshim_wire_format,
            enforces_runc_root_size: facts.enforces_runc_root_size,
            memory_bytes: facts.memory_bytes,
            swap_bytes: facts.swap_bytes,
            content_directory: facts.content_directory.clone(),
            snapshots_directory: facts.snapshots_directory.clone(),
        }))
    }

    type SyncStream = ReceiverStream<Result<SyncResponse, Status>>;

    /// Opens the stream on which the worker is kept in step. The worker first
    /// says everything it holds, ends that with `Complete`, and then says
    /// each change as it is stored. A stream opened later takes the place of
    /// this one, from which nothing more is then read.
    async fn sync(
        &self,
        request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        let incoming = request.into_inner();
        let (responses, stream) = mpsc::channel(STREAM_BUFFER);
        let outbox = Arc::new(Outbox::default());
        let (reader, replaced) = oneshot::channel();
        {
            let snapshot = self.database().snapshot();
            let state = snapshot.state();
            outbox.push(Item::WorkerStatus);
            for namespace in state.namespace_configs().keys() {
                outbox.push(Item::NamespaceStatus(namespace.clone()));
            }
            for pod in state.pods().values() {
                outbox.push(Item::Pod(pod.id.clone()));
            }
            outbox.push(Item::Complete);
            *lock(&self.shared.stream) = Some(OpenStream {
                outbox: Arc::clone(&outbox),
                _reader: reader,
            });
        }
        let receiver = self.clone();
        let receiving = Arc::clone(&outbox);
        spawn(async move { receiver.receive(incoming, receiving, replaced).await });
        let deliverer = self.clone();
        spawn(async move { deliverer.deliver(outbox, responses).await });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    type ListPodRunsStream = Iter<IntoIter<Result<ListPodRunsResponse, Status>>>;

    /// Lists the runs the worker keeps for a pod, oldest first, each spec
    /// before the first run that started from it.
    async fn list_pod_runs(
        &self,
        request: Request<ListPodRunsRequest>,
    ) -> Result<Response<Self::ListPodRunsStream>, Status> {
        let pod_id = request.into_inner().pod_id;
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        if state.pod(&pod_id).is_none() {
            return Err(Status::not_found(format!("no pod has the id `{pod_id}`")));
        }
        let mut sent = BTreeSet::new();
        let mut records = Vec::new();
        for run in state.runs_of(&pod_id) {
            if sent.insert(run.spec_id.clone())
                && let Some(spec) = state.spec(&run.spec_id)
            {
                records.push(Ok(ListPodRunsResponse {
                    record: Some(list_pod_runs_response::Record::PodSpec(spec.clone())),
                }));
            }
            records.push(Ok(ListPodRunsResponse {
                record: Some(list_pod_runs_response::Record::PodRun(run.clone())),
            }));
        }
        Ok(Response::new(iter(records)))
    }
}
