//! Both roles' decisions run against each other, through the outboxes each
//! end of a `Sync` stream sends from. Callers start, stop, restart, and remove
//! pods, and change and remove namespaces. Each of these happens at a random
//! point:
//!
//! - A stream breaks. What was on its way on it may still arrive, until the
//!   next stream opens.
//! - A disk is full for a while. It stores nothing, and still answers a
//!   change that writes nothing, such as a refusal, as the database does.
//! - The worker's disk is slow, and what the worker was sent waits.
//! - The worker refuses what it is asked of a pod.
//! - pamird restarts, with its runs' containers running or gone, or the
//!   machine does.
//! - A store is lost, or put back from a copy.
//!
//! In half the histories, the worker has fewer blocks of host ids than there
//! are namespaces. The stores, the streams, and the pod runner are stand-ins in
//! memory, so that a history of hundreds of steps takes a few milliseconds.
//!
//! At every step, no container runs that the records do not account for, and
//! the control role shows and frees nothing that its worker has not
//! confirmed. However a history went, once nothing is left to say or to do,
//! both roles hold the same pods and configs, and each pod runs as it was
//! asked to.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    future::ready,
    mem,
};

use insta::assert_snapshot;
use pamir_database::{Records, Write};
use pamir_grpc_transport::outbox::{self, Outbox};
use pamir_records::{
    control::{
        AllStatuses, Configuration, Control, ControlChange, ControlEffect, ControlState, Phase,
        Removal, Start, desired_pod, desired_pods, fill_namespace_config, fill_worker_config,
        next_removal, phase, removing_pods,
        schema::{Namespace, TenantLimits},
    },
    shared::{
        PodKey,
        schema::{
            Container, DesiredState, Manager, NamespaceConfig, NetworkMode, Pod, PodRun,
            PodRunState, PodSpec, RestartPolicy,
        },
    },
    worker::{
        AllDesired, Asked, Effect, NO_IDS, RunStart, Worker, WorkerChange, WorkerRecord,
        WorkerState, is_live, live_run, namespace_status, next_run_removal, pod_status, start_plan,
        worker_status,
    },
};
use pamir_worker_api::schema::{
    Complete, DesiredPod, NamespaceRemoved, PodGone, PodRemoved,
    sync_request::Statement as Request, sync_response::Statement as Response,
};
use prost_types::{Duration, Timestamp};
use tokio::select;

/// Numbers that look random and are the same for the same seed: Marsaglia's
/// xorshift.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Random {
        Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    /// A number below `limit`.
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let limit = u64::try_from(limit).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.0 % limit).unwrap_or(0)
    }

    /// One of `items`, taken out, where there is any.
    fn take<T>(&mut self, items: &mut Vec<T>) -> Option<T> {
        (!items.is_empty()).then(|| items.remove(self.below(items.len())))
    }
}

/// What either role has yet to say, built from its records when it says it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Item {
    /// The worker's config, or its status.
    Worker,
    /// A namespace's config, or its status.
    Namespace(String),
    /// A pod, or its status.
    Pod(String),
    Complete,
    NamespaceRemoved(String),
    PodRemoved(String),
}

impl outbox::Item for Item {
    fn coalesces(&self) -> bool {
        match self {
            Item::Worker | Item::Namespace(_) | Item::Pod(_) => true,
            Item::Complete | Item::NamespaceRemoved(_) | Item::PodRemoved(_) => false,
        }
    }
}

/// The next item of `outbox`, where it holds one.
async fn next(outbox: &Outbox<Item>) -> Option<Item> {
    select! {
        biased;
        item = outbox.next() => item?.ok(),
        () = ready(()) => None,
    }
}

/// One sync stream, and what each end holds of the full sync that opens it.
struct Stream {
    /// The control role's outbox, once it has taken all of the worker's
    /// statuses.
    control: Option<Outbox<Item>>,
    worker: Outbox<Item>,
    requests: VecDeque<Request>,
    responses: VecDeque<Response>,
    statuses: Option<AllStatuses>,
    all_desired: Option<AllDesired>,
}

/// What a history met, which shows that the seeds reach what the test is for.
#[derive(Debug, Default)]
struct Met {
    restarts: u32,
    restarts_that_cut_a_stop: u32,
    machine_restarts: u32,
    streams_lost: u32,
    late_messages: u32,
    changes_not_stored: u32,
    changes_that_waited: u32,
    refusals: u32,
    refusals_of_pods_that_could_be_read: u32,
    starts_cut_with_containers: u32,
    calls_between_the_statuses_and_the_list: u32,
    worker_stores_lost: u32,
    worker_stores_put_back: u32,
    control_stores_lost: u32,
    control_stores_put_back: u32,
    runs: u32,
    runs_without_ids: u32,
    pods_whose_name_was_held: u32,
}

struct Simulation {
    random: Random,
    seconds: i64,
    /// Whether the worker has fewer blocks of host ids than there are
    /// namespaces.
    scarce: bool,
    /// Whether a role's disk may be full.
    fills: bool,
    control_full: bool,
    worker_full: bool,
    /// The last id given to a pod or a spec.
    id: u32,
    control: ControlState,
    /// Each role's store as a copy was last taken.
    control_copy: ControlState,
    worker_copy: WorkerState,
    worker: WorkerState,
    /// What the worker was sent and has yet to store, while its disk is slow,
    /// each with the number of the stream it came on.
    waiting: VecDeque<(u32, WorkerChange)>,
    slow: bool,
    stream: Option<Stream>,
    /// The number of the last stream opened.
    streams: u32,
    /// What was on its way on the stream before, which still arrives until
    /// the next stream takes its place.
    late: VecDeque<Request>,
    /// The effects of each stored change that a role has yet to act on, in
    /// the store's order.
    control_effects: VecDeque<Vec<ControlEffect>>,
    worker_effects: VecDeque<Vec<Effect>>,
    /// The steps the pod runner has yet to finish. It finishes them in any
    /// order, as steps for different pods go on at once.
    pod_runner: Vec<Effect>,
    /// The ended runs whose pairs of addresses the pod runner has yet to free.
    freeing: Vec<u64>,
    /// The runs that have a container running.
    containers: BTreeSet<u64>,
    /// Whether the control role takes calls, and sweeps. One whose store was
    /// lost or put back does neither until it is in step.
    takes_calls: bool,
    /// What was wrong with a change that was stored, for the next check.
    wrong: Option<String>,
    /// Whether the control role's store was lost, or either role's was put
    /// back, since the roles last agreed. The worker may then have pods that
    /// the control role does not know.
    behind: bool,
    /// How many runs began of each generation of each pod.
    begun: BTreeMap<(String, u64), u32>,
    met: Met,
}

const RUNSC: &str = "runsc";

const NAMESPACES: [&str; 2] = ["shop", "edge"];

/// The worker's settings. A `scarce` range of host ids has one block.
fn settings(scarce: bool) -> WorkerChange {
    let id_range = if scarce {
        "2113929216-2113994751"
    } else {
        "2113929216-2130706431"
    };
    WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: id_range.to_owned(),
    }
}

/// A namespace made or changed, with a config and an id that differ by
/// `number`.
fn configured(namespace: &str, number: u32) -> ControlChange {
    ControlChange::Configure(Configuration {
        namespaces: vec![Namespace {
            namespace_config: Some(NamespaceConfig {
                namespace: namespace.to_owned(),
                id: format!("{namespace}-{number}"),
                resolvers: vec![format!("10.0.0.{}", number % 200)],
                ended_run_retention: Some(Duration {
                    seconds: 20,
                    nanos: 0,
                }),
                ..NamespaceConfig::default()
            }),
            tenant_limits: Some(TenantLimits {
                runtimes: vec![RUNSC.to_owned()],
                network_modes: vec![NetworkMode::None.into(), NetworkMode::Internet.into()],
                ..TenantLimits::default()
            }),
            ..Namespace::default()
        }],
        ..Configuration::default()
    })
}

impl Simulation {
    fn new(seed: u64) -> Simulation {
        let mut simulation = Simulation {
            random: Random::new(seed),
            seconds: 100,
            scarce: seed.is_multiple_of(2),
            fills: false,
            control_full: false,
            worker_full: false,
            id: 0,
            control: ControlState::default(),
            control_copy: ControlState::default(),
            worker_copy: WorkerState::default(),
            worker: WorkerState::default(),
            waiting: VecDeque::new(),
            slow: false,
            stream: None,
            streams: 0,
            late: VecDeque::new(),
            control_effects: VecDeque::new(),
            worker_effects: VecDeque::new(),
            pod_runner: Vec::new(),
            freeing: Vec::new(),
            containers: BTreeSet::new(),
            takes_calls: true,
            wrong: None,
            behind: false,
            begun: BTreeMap::new(),
            met: Met::default(),
        };
        simulation.hand_worker(settings(simulation.scarce));
        for namespace in NAMESPACES {
            simulation.hand_control(configured(namespace, 0));
        }
        simulation.fills = true;
        simulation
    }

    fn now(&self) -> Timestamp {
        Timestamp {
            seconds: self.seconds,
            nanos: 0,
        }
    }

    fn start(&self) -> RunStart {
        RunStart {
            now: self.now(),
            netshim_wire_format: 1,
        }
    }

    /// Whether a disk that is `full` refuses a change with `writes` writes.
    fn is_full(&mut self, full: bool, writes: usize) -> bool {
        let refused = self.fills && full && writes > 0;
        if refused {
            self.met.changes_not_stored += 1;
        }
        refused
    }

    /// Decides a change of the control role's and applies it, unless the disk
    /// is full, and says whether it was answered. A refusal changes nothing.
    fn hand_control(&mut self, change: ControlChange) -> bool {
        let asks = match &change {
            ControlChange::Configure(_)
            | ControlChange::Start(_)
            | ControlChange::Restart { .. }
            | ControlChange::Stop { .. }
            | ControlChange::Remove { .. } => true,
            ControlChange::TakePodStatus(_)
            | ControlChange::TakeAllStatuses(_)
            | ControlChange::TakeAbsence { .. }
            | ControlChange::TakeWorkerStatus(_)
            | ControlChange::TakeNamespaceStatus(_) => false,
        };
        if let Ok((effects, writes)) = Control::decide(&self.control, change) {
            if self.is_full(self.control_full, writes.len()) {
                return false;
            }
            let before = self.control.clone();
            for write in &writes {
                Control::apply(&mut self.control, write, 0);
            }
            if !asks {
                self.check_what_is_asked(&before);
            }
            self.control_effects.push_back(effects);
        }
        true
    }

    /// What the worker says changes nothing that callers asked of a pod, but
    /// for the removal of a pod whose spec asks for it at its end.
    fn check_what_is_asked(&mut self, before: &ControlState) {
        for pod in before.pods().values() {
            let Some(now) = self.control.pod_by_id(&pod.id) else {
                continue;
            };
            let removed = now.desired_state() == DesiredState::Removed
                && before
                    .spec(&pod.spec_id)
                    .is_some_and(|spec| spec.auto_remove);
            if now.desired_state() != pod.desired_state() && !removed {
                self.wrong = Some(format!(
                    "{} was to be {:?}, and is to be {:?}, which no one asked",
                    pod.id,
                    pod.desired_state(),
                    now.desired_state()
                ));
            }
        }
    }

    /// Decides a change of the worker role's, as [`Simulation::hand_control`]
    /// does. What the worker was sent before is stored first.
    fn hand_worker(&mut self, change: WorkerChange) -> bool {
        self.store_waiting();
        self.store_worker(change)
    }

    /// Stores what waits for the worker's disk, in order. A change that is
    /// not stored ends the stream it came on.
    fn store_waiting(&mut self) {
        while let Some((stream, change)) = self.waiting.pop_front() {
            if !self.store_worker(change) && stream == self.streams {
                self.stream = None;
            }
        }
    }

    /// Hands a change that a stream brought, which waits where the disk is
    /// slow. It says whether the stream goes on.
    fn hand_worker_from_stream(&mut self, change: WorkerChange) -> bool {
        if self.slow {
            self.met.changes_that_waited += 1;
            self.waiting.push_back((self.streams, change));
            return true;
        }
        self.store_worker(change)
    }

    fn store_worker(&mut self, change: WorkerChange) -> bool {
        if let Ok((effects, writes)) = Worker::decide(&self.worker, change) {
            if self.is_full(self.worker_full, writes.len()) {
                return false;
            }
            for write in &writes {
                if let Write::Put(WorkerRecord::PodRun(run)) = write {
                    self.count_run(run);
                }
                if let Write::Put(WorkerRecord::Pod(pod)) = write
                    && self.worker.pod(&pod.id).is_none()
                    && self.worker.pods_named(&PodKey::of(pod)).next().is_some()
                {
                    self.met.pods_whose_name_was_held += 1;
                }
                Worker::apply(&mut self.worker, write, 0);
            }
            self.worker_effects.push_back(effects);
        }
        true
    }

    /// Counts a run that begins, and gives the pod runner the pair of one that
    /// ends.
    fn count_run(&mut self, run: &PodRun) {
        let before = self.worker.run(run.number);
        if before.is_none() {
            self.met.runs += 1;
            if run.end_reason == NO_IDS {
                self.met.runs_without_ids += 1;
            }
            *self
                .begun
                .entry((run.pod_id.clone(), run.generation))
                .or_default() += 1;
        }
        if before.is_some_and(is_live) && !is_live(run) && run.address.is_some() {
            self.freeing.push(run.number);
        }
    }

    /// The control role acts on its next stored change. It is false where
    /// there is none.
    fn act_control(&mut self) -> bool {
        let Some(effects) = self.control_effects.pop_front() else {
            return false;
        };
        let outbox = self
            .stream
            .as_ref()
            .and_then(|stream| stream.control.as_ref());
        for effect in effects {
            let item = match effect {
                ControlEffect::SendWorkerConfig => Item::Worker,
                ControlEffect::SendNamespaceConfig { namespace } => Item::Namespace(namespace),
                ControlEffect::SendNamespaceRemoved { namespace } => {
                    Item::NamespaceRemoved(namespace)
                }
                ControlEffect::SendPod { pod_id } => Item::Pod(pod_id),
                ControlEffect::SendPodRemoved { pod_id } => Item::PodRemoved(pod_id),
                ControlEffect::PodChanged { .. }
                | ControlEffect::PodRemoved { .. }
                | ControlEffect::AlreadyStarted { .. }
                | ControlEffect::ConfigChanged => continue,
            };
            if let Some(outbox) = outbox {
                outbox.push(item);
            }
        }
        true
    }

    fn act_worker(&mut self) -> bool {
        let Some(effects) = self.worker_effects.pop_front() else {
            return false;
        };
        for effect in effects {
            let item = match effect {
                Effect::PodChanged { pod_id } => Item::Pod(pod_id),
                Effect::PodGone { pod_id } => Item::PodRemoved(pod_id),
                Effect::PodRefused { message, .. } => {
                    self.met.refusals += 1;
                    if !message.contains("no manager") {
                        self.met.refusals_of_pods_that_could_be_read += 1;
                    }
                    continue;
                }
                Effect::WorkerConfigChanged => Item::Worker,
                Effect::NamespaceConfigChanged { namespace }
                | Effect::NamespaceStatusChanged { namespace } => Item::Namespace(namespace),
                step @ (Effect::StartRun { .. }
                | Effect::StopRun { .. }
                | Effect::RemovePod { .. }
                | Effect::RunDue { .. }
                | Effect::BlockEmptied { .. }) => {
                    self.pod_runner.push(step);
                    continue;
                }
                Effect::RunRemoved { .. } | Effect::NamespaceConfigDropped { .. } => continue,
            };
            if let Some(stream) = &self.stream {
                stream.worker.push(item);
            }
        }
        true
    }

    /// Opens a stream, on which the worker first lists what it holds. It takes
    /// the place of the one before, from which nothing more is read.
    fn open(&mut self) {
        self.late.clear();
        self.streams += 1;
        let worker = Outbox::new();
        worker.push(Item::Worker);
        for namespace in self.worker.namespace_configs().keys() {
            worker.push(Item::Namespace(namespace.clone()));
        }
        for pod in self.worker.pods().values() {
            worker.push(Item::Pod(pod.id.clone()));
        }
        worker.push(Item::Complete);
        self.stream = Some(Stream {
            control: None,
            worker,
            requests: VecDeque::new(),
            responses: VecDeque::new(),
            statuses: Some(AllStatuses {
                worker: None,
                namespaces: Vec::new(),
                pods: Vec::new(),
            }),
            all_desired: Some(AllDesired {
                worker_config: None,
                namespace_configs: Vec::new(),
                pods: Vec::new(),
                start: self.start(),
            }),
        });
    }

    /// What the control role says of `item`, with the namespace's config
    /// ahead of each pod.
    fn requests(&self, item: Item) -> Vec<Request> {
        let config = |namespace: &str| {
            self.control
                .namespace(namespace)
                .and_then(|namespace| namespace.namespace_config.as_ref())
                .map(|config| Request::NamespaceConfig(fill_namespace_config(config)))
        };
        match item {
            Item::Worker => vec![Request::WorkerConfig(fill_worker_config(
                &self.control.worker_config().cloned().unwrap_or_default(),
            ))],
            Item::Namespace(namespace) => config(&namespace).into_iter().collect(),
            Item::Pod(pod_id) => desired_pod(&self.control, &pod_id)
                .into_iter()
                .flat_map(|desired| {
                    config(&desired.pod.namespace)
                        .into_iter()
                        .chain([Request::DesiredPod(DesiredPod {
                            pod: Some(desired.pod),
                            spec: desired.spec,
                        })])
                })
                .collect(),
            Item::Complete => vec![Request::Complete(Complete {})],
            Item::NamespaceRemoved(namespace) => self
                .control
                .namespace(&namespace)
                .is_none()
                .then_some(Request::NamespaceRemoved(NamespaceRemoved { namespace }))
                .into_iter()
                .collect(),
            Item::PodRemoved(pod_id) => vec![Request::PodRemoved(PodRemoved { pod_id })],
        }
    }

    /// A stream breaks. Some of what was on its way may still arrive.
    fn lose_stream(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.met.streams_lost += 1;
            if stream.all_desired.is_none() {
                self.late = stream.requests;
            }
        }
        // A caller often removes a pod just then that the worker has yet to
        // store, since the histories come to it too seldom by themselves.
        let stored_later = self.waiting.iter().find_map(|(_, change)| {
            if let WorkerChange::Desire { pod, .. } = change {
                Some(PodKey::of(pod))
            } else {
                None
            }
        });
        if let Some(key) = stored_later
            && self.takes_calls
            && self.random.below(2) == 0
        {
            self.remove(key);
        }
    }

    /// A caller stops a pod and removes it.
    fn remove(&mut self, key: PodKey) {
        self.hand_control(ControlChange::Stop { key: key.clone() });
        self.hand_control(ControlChange::Remove {
            key,
            by: Removal::Caller,
        });
    }

    /// The change of a request that comes after the list, where it has one.
    /// Now and then the pod it names cannot be read, which stands for any
    /// reason a worker has to refuse one.
    fn change_of(&mut self, request: Request) -> Option<WorkerChange> {
        let start = self.start();
        Some(match request {
            Request::WorkerConfig(config) => WorkerChange::HoldWorkerConfig(config),
            Request::NamespaceConfig(config) => WorkerChange::HoldNamespaceConfig(config),
            Request::DesiredPod(DesiredPod {
                pod: Some(pod),
                spec,
            }) => WorkerChange::Desire {
                pod: self.garbled(pod),
                spec,
                start,
            },
            Request::NamespaceRemoved(removed) => WorkerChange::DropNamespaceConfig {
                namespace: removed.namespace,
            },
            Request::PodRemoved(removed) => WorkerChange::Release {
                pod_id: removed.pod_id,
            },
            Request::DesiredPod(DesiredPod { pod: None, .. }) | Request::Complete(_) => {
                return None;
            }
        })
    }

    fn garbled(&mut self, mut pod: Pod) -> Pod {
        if self.fills && self.random.below(3) == 0 {
            pod.manager = Manager::Unspecified.into();
        }
        pod
    }

    fn response(&self, item: Item) -> Option<Response> {
        Some(match item {
            Item::Worker => Response::WorkerStatus(worker_status(&self.worker)),
            Item::Namespace(namespace) => {
                Response::NamespaceStatus(namespace_status(&self.worker, &namespace)?)
            }
            Item::Pod(pod_id) => {
                Response::PodStatus(pod_status(&self.worker, &pod_id, None, None)?)
            }
            Item::Complete => Response::Complete(Complete {}),
            Item::PodRemoved(pod_id) => Response::PodGone(PodGone { pod_id }),
            Item::NamespaceRemoved(_) => return None,
        })
    }

    /// Moves one item or one message along the stream, at the step `step` of
    /// its way. It is false where there is none.
    async fn move_along(&mut self, step: usize) -> bool {
        let Some(mut stream) = self.stream.take() else {
            return false;
        };
        // A change that is not stored ends the stream.
        let mut goes_on = true;
        let moved = match step {
            0 => match next(&stream.worker).await {
                Some(item) => {
                    stream.responses.extend(self.response(item));
                    true
                }
                None => false,
            },
            1 => match stream.responses.pop_front() {
                Some(response) => {
                    goes_on = self.take_response(&mut stream, response);
                    // The changes handed before the failure was seen are
                    // stored if they can be.
                    if !goes_on && stream.control.is_some() {
                        for _ in 0..self.random.below(12) {
                            if let Some(response) = stream.responses.pop_front() {
                                self.take_response(&mut stream, response);
                            }
                        }
                    }
                    true
                }
                None => false,
            },
            2 => match &stream.control {
                Some(outbox) => match next(outbox).await {
                    Some(item) => {
                        stream.requests.extend(self.requests(item));
                        true
                    }
                    None => false,
                },
                None => false,
            },
            _ => match stream.requests.pop_front() {
                Some(request) => {
                    goes_on = self.take_request(&mut stream, request);
                    if !goes_on && stream.all_desired.is_none() {
                        for _ in 0..self.random.below(12) {
                            if let Some(request) = stream.requests.pop_front() {
                                self.take_request(&mut stream, request);
                            }
                        }
                    }
                    true
                }
                None => false,
            },
        };
        self.stream = goes_on.then_some(stream);
        moved
    }

    /// The control role takes one thing the worker said, and says whether the
    /// stream goes on.
    fn take_response(&mut self, stream: &mut Stream, response: Response) -> bool {
        if let Some(mut statuses) = stream.statuses.take() {
            match response {
                Response::WorkerStatus(status) => statuses.worker = Some(status),
                Response::NamespaceStatus(status) => statuses.namespaces.push(status),
                Response::PodStatus(status) => statuses.pods.push(status),
                Response::PodGone(_) => {}
                Response::Complete(_) => {
                    if !self.hand_control(ControlChange::TakeAllStatuses(statuses)) {
                        return false;
                    }
                    // The role waits until the statuses are acted on, and then
                    // queues the list with no wait between. A call stored
                    // meanwhile is in the list, and is acted on after it.
                    let handed = self.control_effects.len();
                    if self.takes_calls && self.fills && self.random.below(3) == 0 {
                        self.met.calls_between_the_statuses_and_the_list += 1;
                        self.call();
                    }
                    for _ in 0..handed {
                        self.act_control();
                    }
                    let outbox = Outbox::new();
                    outbox.push(Item::Worker);
                    for namespace in self.control.namespaces().keys() {
                        outbox.push(Item::Namespace(namespace.clone()));
                    }
                    for desired in desired_pods(&self.control) {
                        outbox.push(Item::Pod(desired.pod.id));
                    }
                    outbox.push(Item::Complete);
                    for pod_id in removing_pods(&self.control) {
                        outbox.push(Item::PodRemoved(pod_id.to_owned()));
                    }
                    stream.control = Some(outbox);
                    // The control role's store was replaced. Its namespaces are
                    // made again, and callers start again each pod that it no
                    // longer knows, while the worker still has the old one.
                    if !mem::replace(&mut self.takes_calls, true) {
                        for namespace in NAMESPACES {
                            self.id += 1;
                            self.hand_control(configured(namespace, self.id));
                        }
                        let held: BTreeSet<PodKey> =
                            self.worker.pods().values().map(PodKey::of).collect();
                        for key in held {
                            let change = self.start_of(key);
                            self.hand_control(change);
                        }
                    }
                    return true;
                }
            }
            stream.statuses = Some(statuses);
            return true;
        }
        let change = match response {
            Response::WorkerStatus(status) => ControlChange::TakeWorkerStatus(status),
            Response::NamespaceStatus(status) => ControlChange::TakeNamespaceStatus(status),
            Response::PodStatus(status) => ControlChange::TakePodStatus(status),
            Response::PodGone(gone) => ControlChange::TakeAbsence {
                pod_id: gone.pod_id,
            },
            Response::Complete(_) => return true,
        };
        self.hand_control(change)
    }

    /// The worker role takes one thing the control role said, and says whether
    /// the stream goes on.
    fn take_request(&mut self, stream: &mut Stream, request: Request) -> bool {
        if let Some(mut all_desired) = stream.all_desired.take() {
            match request {
                Request::WorkerConfig(config) => all_desired.worker_config = Some(config),
                Request::NamespaceConfig(config) => all_desired.namespace_configs.push(config),
                Request::DesiredPod(desired) => {
                    if let Some(pod) = desired.pod {
                        all_desired.pods.push(Asked {
                            pod: self.garbled(pod),
                            spec: desired.spec,
                        });
                    }
                }
                Request::NamespaceRemoved(_) | Request::PodRemoved(_) => {}
                Request::Complete(_) => {
                    all_desired.start = self.start();
                    return self.hand_worker_from_stream(WorkerChange::TakeAllDesired(all_desired));
                }
            }
            stream.all_desired = Some(all_desired);
            return true;
        }
        match self.change_of(request) {
            Some(change) => self.hand_worker_from_stream(change),
            None => true,
        }
    }

    /// Whether the pod runner waits before it takes `step`: where a namespace
    /// has no host ids, it begins another run of a pod that restarts by itself
    /// only now and then.
    fn waits(&self, step: &Effect) -> bool {
        if let Effect::RunDue { pod_id } = step
            && let Some(pod) = self.worker.pod(pod_id)
            && let Some(spec) = self.worker.spec(&pod.spec_id)
            && spec.restart() == RestartPolicy::Always
            && self.worker.latest_run(pod_id).is_some()
        {
            return namespace_status(&self.worker, &pod.namespace)
                .is_some_and(|status| !status.problems.is_empty());
        }
        false
    }

    /// The pod runner finishes one step, or frees the pair of an ended run. It
    /// is false where it has nothing to do. While a history is `settling`, each
    /// step it takes is over at once, and it takes none that waits. A step
    /// whose change is not stored is taken again.
    fn work(&mut self, settling: bool) -> bool {
        // The pod runner's changes wait for a slow disk too.
        if self.slow {
            return false;
        }
        let start = self.start();
        let now = self.now();
        let mut ready: Vec<usize> = (0..self.pod_runner.len())
            .filter(|step| !settling || !self.waits(&self.pod_runner[*step]))
            .collect();
        let Some(step) = self.random.take(&mut ready) else {
            let Some(run) = self.random.take(&mut self.freeing) else {
                return false;
            };
            if !self.hand_worker(WorkerChange::FreeAddress { run }) {
                self.freeing.push(run);
            }
            return true;
        };
        let step = self.pod_runner.remove(step);
        // A stop takes a grace period, so it is often not over yet.
        if matches!(step, Effect::StopRun { .. }) && !settling && self.random.below(5) > 0 {
            self.pod_runner.push(step);
            return true;
        }
        let change = match step.clone() {
            // The run's containers run for a while before it is stored so.
            Effect::StartRun { run } => {
                if !self.worker.run(run).is_some_and(is_live) {
                    return true;
                }
                if self.containers.insert(run) {
                    self.pod_runner.push(step);
                    return true;
                }
                WorkerChange::RunRunning { run, now }
            }
            Effect::StopRun { run, reason } => {
                self.containers.remove(&run);
                WorkerChange::EndRun {
                    run,
                    reason,
                    message: String::new(),
                    now,
                }
            }
            Effect::RunDue { pod_id } => WorkerChange::BeginRun { pod_id, start },
            Effect::BlockEmptied { block } => WorkerChange::GiveUpBlock { block },
            Effect::RemovePod { pod_id } => {
                let held = self
                    .freeing
                    .iter()
                    .position(|run| self.worker.runs_of(&pod_id).any(|of| of.number == *run));
                if let Some(held) = held {
                    self.pod_runner.push(step);
                    let run = self.freeing.remove(held);
                    if !self.hand_worker(WorkerChange::FreeAddress { run }) {
                        self.freeing.push(run);
                    }
                    return true;
                }
                if live_run(&self.worker, &pod_id).is_some() {
                    self.pod_runner.push(step);
                    return true;
                }
                WorkerChange::FinishRemoval { pod_id }
            }
            Effect::PodChanged { .. }
            | Effect::PodGone { .. }
            | Effect::PodRefused { .. }
            | Effect::RunRemoved { .. }
            | Effect::WorkerConfigChanged
            | Effect::NamespaceConfigChanged { .. }
            | Effect::NamespaceConfigDropped { .. }
            | Effect::NamespaceStatusChanged { .. } => return true,
        };
        if !self.hand_worker(change) {
            self.pod_runner.push(step);
        }
        true
    }

    /// The containers of a running run exit by themselves.
    fn exit(&mut self) {
        let mut running: Vec<u64> = self
            .worker
            .runs()
            .values()
            .filter(|run| run.state() == PodRunState::Running)
            .map(|run| run.number)
            .collect();
        if let Some(run) = self.random.take(&mut running) {
            self.pod_runner.push(Effect::StopRun {
                run,
                reason: "exited".to_owned(),
            });
        }
    }

    /// pamird restarts: what it held in memory is gone, and the start plan
    /// says what to go on with. Now and then the containers are gone too, and
    /// after a restart of the machine they always are. pamird is not up until
    /// the plan's changes are stored.
    fn restart(&mut self, machine: bool) {
        // Some of what waited for the disk was stored.
        self.slow = false;
        self.waiting
            .truncate(self.random.below(self.waiting.len() + 1));
        self.store_waiting();
        self.late.clear();
        let fills = mem::replace(&mut self.fills, false);
        if machine {
            self.met.machine_restarts += 1;
        }
        self.met.restarts += 1;
        if self
            .pod_runner
            .iter()
            .chain(self.worker_effects.iter().flatten())
            .any(|step| matches!(step, Effect::StopRun { .. }))
        {
            self.met.restarts_that_cut_a_stop += 1;
        }
        self.stream = None;
        self.control_effects.clear();
        self.worker_effects.clear();
        self.pod_runner.clear();
        let kept = !machine && self.random.below(4) > 0;
        if !kept {
            self.containers.clear();
        }
        let starting = |run: &&u64| {
            self.worker
                .run(**run)
                .is_some_and(|run| run.state() == PodRunState::Starting)
        };
        let cut = self.containers.iter().filter(starting).count();
        self.met.starts_cut_with_containers += u32::try_from(cut).unwrap_or(u32::MAX);
        let plan = start_plan(&self.worker, &self.containers, machine, self.now());
        for change in plan.changes {
            self.hand_worker(change);
        }
        self.freeing = plan.freeing;
        let stops = plan
            .stopping
            .into_iter()
            .map(|(run, reason)| Effect::StopRun {
                run,
                reason: reason.to_owned(),
            });
        let blocks = plan
            .giving_up
            .into_iter()
            .map(|block| Effect::BlockEmptied { block });
        let removals = plan
            .removals
            .into_iter()
            .map(|pod_id| Effect::RemovePod { pod_id });
        let due = plan.due.into_iter().map(|pod_id| Effect::RunDue { pod_id });
        self.pod_runner
            .extend(stops.chain(blocks).chain(removals).chain(due));
        self.fills = fills;
    }

    /// The worker's store is lost, or put back from the copy, with what ran
    /// from it. One put back may have pods that the control role has since let
    /// go of.
    fn replace_worker_store(&mut self) {
        if self.random.below(2) == 0 {
            self.met.worker_stores_lost += 1;
            self.worker = WorkerState::default();
        } else {
            self.met.worker_stores_put_back += 1;
            self.worker = self.worker_copy.clone();
            self.behind = true;
        }
        self.waiting.clear();
        self.containers.clear();
        self.restart(false);
        let fills = mem::replace(&mut self.fills, false);
        self.hand_worker(settings(self.scarce));
        self.fills = fills;
    }

    /// The control role's store is lost, or put back from the copy.
    fn replace_control_store(&mut self) {
        if self.random.below(4) == 0 {
            self.met.control_stores_lost += 1;
            self.control = ControlState::default();
        } else {
            self.met.control_stores_put_back += 1;
            self.control = self.control_copy.clone();
        }
        self.restart(false);
        self.takes_calls = false;
        self.behind = true;
    }

    /// A caller asks for something, of one of four pods in two namespaces.
    fn call(&mut self) {
        if !self.takes_calls {
            return;
        }
        let namespace = NAMESPACES[self.random.below(NAMESPACES.len())];
        let key = PodKey {
            namespace: namespace.to_owned(),
            name: ["web", "job"][self.random.below(2)].to_owned(),
        };
        self.id += 1;
        let spec_id = format!("spec-{}", self.id);
        let change = match self.random.below(12) {
            0..=3 => self.start_of(key),
            4 | 5 => ControlChange::Stop { key },
            6 => ControlChange::Restart {
                key,
                spec: None,
                spec_id,
            },
            7 => ControlChange::Restart {
                key,
                spec: Some(self.spec()),
                spec_id,
            },
            8 | 9 => {
                self.remove(key);
                return;
            }
            10 => ControlChange::Configure(Configuration {
                removed_namespaces: vec![namespace.to_owned()],
                ..Configuration::default()
            }),
            _ => configured(namespace, self.id),
        };
        self.hand_control(change);
    }

    /// A start of a new pod at `key`.
    fn start_of(&mut self, key: PodKey) -> ControlChange {
        self.id += 1;
        ControlChange::Start(Start {
            key,
            manager: Manager::Tenant,
            spec: self.spec(),
            pod_id: format!("id-{}", self.id),
            spec_id: format!("spec-{}", self.id),
            now: self.now(),
        })
    }

    /// A spec that no other call gave.
    fn spec(&mut self) -> PodSpec {
        let restart = [RestartPolicy::Always, RestartPolicy::Never][self.random.below(2)];
        let network = [NetworkMode::None, NetworkMode::Internet][self.random.below(2)];
        PodSpec {
            runtime: RUNSC.to_owned(),
            restart: restart.into(),
            auto_remove: restart == RestartPolicy::Never && self.random.below(3) == 0,
            network: network.into(),
            containers: vec![Container {
                name: "app".to_owned(),
                image: format!("sha256:{:064x}", self.id),
                ..Container::default()
            }],
            ..PodSpec::default()
        }
    }

    /// Each role's retention sweep removes the first thing whose time is up.
    /// No removal that a sweep hands is refused.
    fn sweep(&mut self) -> Result<(), String> {
        if self.takes_calls
            && let Some((key, due)) = next_removal(&self.control)
            && due.seconds <= self.seconds
        {
            let answered = self.hand_control(ControlChange::Remove {
                key: key.clone(),
                by: Removal::Retention,
            });
            let kept = self
                .control
                .pod(&key)
                .is_some_and(|pod| pod.desired_state() != DesiredState::Removed);
            if answered && kept {
                return Err(format!("the removal of {} was refused", key.text()));
            }
        }
        if !self.slow
            && let Some((run, due)) = next_run_removal(&self.worker)
            && due.seconds <= self.seconds
        {
            let answered = self.hand_worker(WorkerChange::RemoveRun { run });
            if answered && self.worker.run(run).is_some() {
                return Err(format!("the removal of run {run} was refused"));
            }
        }
        Ok(())
    }

    /// One random step.
    async fn step(&mut self) -> Result<(), String> {
        self.seconds += i64::try_from(self.random.below(3)).unwrap_or(0);
        match self.random.below(200) {
            0..=39 => self.call(),
            40..=43 => {
                if let Some(request) = self.late.pop_front()
                    && let Some(change) = self.change_of(request)
                {
                    self.met.late_messages += 1;
                    self.hand_worker_from_stream(change);
                }
            }
            44 => self.slow = true,
            45 => {
                self.control_full = false;
                self.worker_full = false;
            }
            46 => {
                self.slow = false;
                self.store_waiting();
            }
            47..=99 => {
                for _ in 0..4 {
                    let step = self.random.below(4);
                    self.move_along(step).await;
                }
            }
            100..=129 => {
                self.work(false);
            }
            130..=154 => {
                self.act_control();
            }
            155..=179 => {
                self.act_worker();
            }
            180..=183 => self.exit(),
            184..=185 => self.sweep()?,
            186 => match self.random.below(2) {
                0 => self.control_full = true,
                _ => self.worker_full = true,
            },
            187..=189 => self.lose_stream(),
            190..=191 => {
                let machine = self.random.below(4) == 0;
                self.restart(machine);
            }
            192 => self.control_copy = self.control.clone(),
            193 => self.worker_copy = self.worker.clone(),
            194 if self.random.below(2) == 0 => self.replace_worker_store(),
            195 if self.random.below(2) == 0 => self.replace_control_store(),
            _ => {
                if self.stream.is_none() {
                    self.open();
                }
            }
        }
        self.check_step()
    }

    /// What must hold at every step.
    fn check_step(&self) -> Result<(), String> {
        if let Some(wrong) = &self.wrong {
            return Err(wrong.clone());
        }
        for pod in self.control.pods().values() {
            ensure(self.control.spec(&pod.spec_id).is_some(), || {
                format!("the control role does not hold the spec of {}", pod.id)
            })?;
        }
        for number in &self.containers {
            let run = self
                .worker
                .run(*number)
                .filter(|run| is_live(run))
                .ok_or_else(|| format!("containers of run {number} run, and it is not live"))?;
            let pod = self
                .worker
                .pod(&run.pod_id)
                .ok_or_else(|| format!("containers of run {number} run, of no pod"))?;
            ensure(
                run.id_block == self.worker.id_block_of(&pod.namespace),
                || format!("run {number} uses host ids that its namespace does not hold"),
            )?;
        }
        for pod in self.worker.pods().values() {
            ensure(
                pod.desired_state() == DesiredState::Removed
                    || live_run(&self.worker, &pod.id).is_none()
                    || self.worker.pods_named(&PodKey::of(pod)).count() == 1,
                || format!("{} runs while an earlier pod has its name", pod.id),
            )?;
        }
        if self.behind {
            return Ok(());
        }
        for pod in self.worker.pods().values() {
            let Some(asked) = self.control.pod_by_id(&pod.id) else {
                return Err(format!(
                    "the control role let go of {}, which the worker has",
                    pod.id
                ));
            };
            let restart = self
                .control
                .spec(&asked.spec_id)
                .map_or(RestartPolicy::Unspecified, |spec| spec.restart());
            let phase = phase(asked, restart, self.control.status(&asked.id));
            let live = live_run(&self.worker, &pod.id).is_some();
            ensure(
                !live || !matches!(phase, Phase::Stopped | Phase::Ended),
                || format!("{} is shown as {phase:?}, and a run of it is live", pod.id),
            )?;
        }
        for pod in self.worker.pods().values() {
            ensure(
                self.worker.pods_named(&PodKey::of(pod)).count() == 1,
                || format!("the worker has another pod with the name of {}", pod.id),
            )?;
        }
        Ok(())
    }

    /// Goes on until nothing is left to say or to do.
    async fn settle(&mut self) -> Result<(), String> {
        // A pod that the worker refused may be asked for again only at the
        // next full sync.
        self.slow = false;
        self.store_waiting();
        self.check_step()?;
        self.stream = None;
        for _ in 0..20_000 {
            if self.stream.is_none() {
                self.open();
            }
            let mut moved = self.act_control() | self.act_worker() | self.work(true);
            for step in 0..4 {
                moved |= self.move_along(step).await;
            }
            if !moved {
                return Ok(());
            }
            self.check_step()?;
        }
        Err(format!("it does not settle: {:?}", self.pod_runner))
    }

    /// Settles, checks, and then lets the time of everything pass that waits
    /// for its time, sweeps, and checks again. What is left then is each pod
    /// that restarts by itself, or that has a live run, with its latest run
    /// alone.
    async fn settle_and_check(&mut self) -> Result<(), String> {
        self.fills = false;
        self.settle().await?;
        self.check()?;
        self.behind = false;
        self.seconds += 60;
        while next_removal(&self.control).is_some() || next_run_removal(&self.worker).is_some() {
            self.sweep()?;
            self.settle().await?;
        }
        self.check()?;
        for pod in self.control.pods().values() {
            let always = self
                .control
                .spec(&pod.spec_id)
                .is_some_and(|spec| spec.restart() == RestartPolicy::Always);
            // A stopped pod is over too, unless it restarts by itself.
            ensure(always || live_run(&self.worker, &pod.id).is_some(), || {
                format!("{} is over, and is kept past its time", pod.id)
            })?;
            ensure(self.worker.runs_of(&pod.id).count() <= 1, || {
                format!("an older run of {} is kept past its time", pod.id)
            })?;
        }
        self.fills = true;
        Ok(())
    }

    /// What must hold once a history has settled.
    fn check(&self) -> Result<(), String> {
        self.check_step()?;
        ensure(removing_pods(&self.control).next().is_none(), || {
            "a removal is not done".to_owned()
        })?;
        ensure(
            self.control.pods().len() == self.worker.pods().len(),
            || "the worker holds other pods than are asked for".to_owned(),
        )?;
        for pod in self.control.pods().values() {
            self.check_pod(pod)
                .map_err(|wrong| format!("{} {}: {wrong}", pod.id, pod.name))?;
        }
        for run in self.worker.runs().values() {
            ensure(self.worker.pod(&run.pod_id).is_some(), || {
                format!("run {} has no pod", run.number)
            })?;
            ensure(is_live(run) || run.address.is_none(), || {
                format!("run {} has ended, and keeps its addresses", run.number)
            })?;
        }
        let namespaces = self.worker.namespace_configs().len();
        let blocks = if self.scarce { 1 } else { NAMESPACES.len() };
        ensure(
            self.control.namespaces().len() == namespaces
                && self.worker.id_blocks().len() == namespaces.min(blocks),
            || "the worker holds other namespaces, or other blocks of ids".to_owned(),
        )?;
        for (name, namespace) in self.control.namespaces() {
            let config = namespace
                .namespace_config
                .as_ref()
                .map(fill_namespace_config);
            ensure(
                self.worker.namespace_config(name) == config.as_ref(),
                || format!("the config of {name} differs"),
            )?;
            ensure(
                self.control.namespace_statuses().get(name)
                    == namespace_status(&self.worker, name).as_ref(),
                || format!("the status of {name} differs"),
            )?;
        }
        for block in self.worker.address_blocks().keys() {
            ensure(self.worker.held_pairs(*block).is_some(), || {
                format!("the block of addresses {block} is left empty")
            })?;
        }
        Ok(())
    }

    /// What must hold of a pod that the worker has.
    fn check_pod(&self, pod: &Pod) -> Result<(), String> {
        ensure(self.worker.pod(&pod.id) == Some(pod), || {
            format!(
                "the control role has it at generation {} {:?} with {}, and the worker {:?}",
                pod.generation,
                pod.desired_state(),
                pod.spec_id,
                self.worker.pod(&pod.id)
            )
        })?;
        ensure(
            self.control.status(&pod.id) == pod_status(&self.worker, &pod.id, None, None).as_ref(),
            || "its status differs".to_owned(),
        )?;
        let spec = self.worker.spec(&pod.spec_id);
        ensure(
            spec.is_some() && spec == self.control.spec(&pod.spec_id),
            || "its spec differs".to_owned(),
        )?;
        for kept in self.worker.specs_of(&pod.id) {
            ensure(
                kept.id == pod.spec_id
                    || self
                        .worker
                        .runs_of(&pod.id)
                        .any(|run| run.spec_id == kept.id),
                || format!("nothing names its spec {}", kept.id),
            )?;
        }
        let live = live_run(&self.worker, &pod.id);
        let restart = spec.map_or(RestartPolicy::Unspecified, |spec| spec.restart());
        let phase = phase(pod, restart, self.control.status(&pod.id));
        ensure((phase == Phase::Running) == live.is_some(), || {
            format!("its phase is {phase:?}")
        })?;
        if pod.desired_state() == DesiredState::Stopped {
            return ensure(live.is_none(), || {
                "it is stopped, and a run of it is live".to_owned()
            });
        }
        ensure(
            live.is_none_or(|run| run.generation == pod.generation && run.spec_id == pod.spec_id),
            || "a run of an earlier generation is live".to_owned(),
        )?;
        if restart == RestartPolicy::Always {
            let latest = self.worker.latest_run(&pod.id);
            let without_ids = latest.is_some_and(|run| run.end_reason == NO_IDS);
            return ensure(live.is_some() || (self.scarce && without_ids), || {
                "it restarts by itself, and no run of it is live".to_owned()
            });
        }
        // A store that was lost, or put back, may have a generation run again.
        let whole = self.met.worker_stores_lost
            + self.met.worker_stores_put_back
            + self.met.control_stores_lost
            + self.met.control_stores_put_back
            == 0;
        let begun = self
            .begun
            .get(&(pod.id.clone(), pod.generation))
            .copied()
            .unwrap_or(0);
        ensure(begun == 1 || (!whole && begun > 1), || {
            format!("its generation ran {begun} times")
        })
    }
}

fn ensure(holds: bool, wrong: impl FnOnce() -> String) -> Result<(), String> {
    if holds { Ok(()) } else { Err(wrong()) }
}

/// Every history settles with both roles agreed: the worker holds each pod and
/// each namespace as the control role has it, and no other, each status is the
/// worker's latest, a stopped pod has no live run, a pod that restarts by
/// itself has one of its generation unless its namespace has no host ids, and a
/// pod that does not has run once at each generation. Once its time is up, what
/// is over is gone. The histories are the same at each run of the test, and it
/// shows how often they met each thing that can go wrong.
///
/// It takes about two seconds, since rare orders of events take many histories
/// to meet.
#[tokio::test(flavor = "current_thread")]
async fn both_roles_agree_after_any_history() -> Result<(), Box<dyn Error>> {
    let mut met = Met::default();
    for seed in 1..=300 {
        let mut simulation = Simulation::new(seed);
        for step in 1..=300 {
            simulation
                .step()
                .await
                .map_err(|wrong| format!("seed {seed}, step {step}: {wrong}"))?;
            if step % 100 == 0 {
                simulation
                    .settle_and_check()
                    .await
                    .map_err(|wrong| format!("seed {seed}, settled at step {step}: {wrong}"))?;
            }
        }
        met.restarts += simulation.met.restarts;
        met.restarts_that_cut_a_stop += simulation.met.restarts_that_cut_a_stop;
        met.machine_restarts += simulation.met.machine_restarts;
        met.streams_lost += simulation.met.streams_lost;
        met.late_messages += simulation.met.late_messages;
        met.changes_not_stored += simulation.met.changes_not_stored;
        met.changes_that_waited += simulation.met.changes_that_waited;
        met.refusals += simulation.met.refusals;
        met.refusals_of_pods_that_could_be_read +=
            simulation.met.refusals_of_pods_that_could_be_read;
        met.starts_cut_with_containers += simulation.met.starts_cut_with_containers;
        met.calls_between_the_statuses_and_the_list +=
            simulation.met.calls_between_the_statuses_and_the_list;
        met.worker_stores_lost += simulation.met.worker_stores_lost;
        met.worker_stores_put_back += simulation.met.worker_stores_put_back;
        met.control_stores_lost += simulation.met.control_stores_lost;
        met.control_stores_put_back += simulation.met.control_stores_put_back;
        met.runs += simulation.met.runs;
        met.runs_without_ids += simulation.met.runs_without_ids;
        met.pods_whose_name_was_held += simulation.met.pods_whose_name_was_held;
    }
    assert_snapshot!(format!("{met:#?}"), @"
    Met {
        restarts: 1299,
        restarts_that_cut_a_stop: 134,
        machine_restarts: 213,
        streams_lost: 639,
        late_messages: 16,
        changes_not_stored: 2217,
        changes_that_waited: 188,
        refusals: 134,
        refusals_of_pods_that_could_be_read: 1,
        starts_cut_with_containers: 11,
        calls_between_the_statuses_and_the_list: 137,
        worker_stores_lost: 95,
        worker_stores_put_back: 104,
        control_stores_lost: 47,
        control_stores_put_back: 159,
        runs: 1352,
        runs_without_ids: 408,
        pods_whose_name_was_held: 15,
    }
    ");
    Ok(())
}
