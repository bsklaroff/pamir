//! The worker role's changes and how each is decided: the worker's rule for
//! what the control role says it should hold, and the facts the pod runner
//! finds as it runs pods. The worker refuses a pod the control role asks for
//! only before it stores anything of it: a namespace it does not hold, a
//! message it cannot read, or a spec it lacks and was not sent. A run it cannot
//! give addresses or ids is stored as ended, with the reason. The worker gives
//! each namespace whose config it holds a block of host ids, and keeps it the
//! namespace's while a live run maps it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_database::{Decision, Write};
use pamir_identifiers::Namespace;
use pamir_netwall::{Block, BlockNumber, Blocks, IdRange, PairNumber};
use prost_types::Timestamp;

use super::{
    Worker, WorkerKey, WorkerRecord, WorkerState,
    rules::{due, is_live, live_run, namespace_status, removable, run_due},
    schema::{AddressBlock, IdBlock, Machine},
};
use crate::limits::{END_MESSAGE_BYTES, cut};
use crate::shared::{
    NETSHIM, PodKey, has_netshim, in_turn,
    schema::{
        AddressPair, DesiredState, Manager, NamespaceConfig, NetworkMode, Pod, PodRun,
        PodRunContainer, PodRunContainerState, PodRunState, PodSpec, RestartPolicy, WorkerConfig,
    },
};

/// A change the worker role is asked to store.
#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a change is moved once, to the thread that decides it"
)]
pub enum WorkerChange {
    /// Records whether the host's IPv4 forwarding was off at pamird's first
    /// start. Only the first is kept.
    RecordForwarding { was_off: bool },
    /// Records the settings of `pamird.conf` that the worker applied.
    ApplySettings {
        address_range: String,
        uplinks: String,
        id_range: String,
    },
    /// The worker's config, as the control role sent it.
    HoldWorkerConfig(WorkerConfig),
    /// A namespace's config, as the control role sent it.
    HoldNamespaceConfig(NamespaceConfig),
    /// A namespace whose config the worker should hold no longer.
    DropNamespaceConfig { namespace: String },
    /// A pod the worker should have, with its spec where the worker lacks it.
    Desire {
        pod: Pod,
        spec: Option<PodSpec>,
        start: RunStart,
    },
    /// Everything the worker should have, as the control role lists it at a
    /// full sync.
    TakeAllDesired(AllDesired),
    /// A pod the worker should have no longer.
    Release { pod_id: String },
    /// The pod runner has taken down what a pod being removed had.
    FinishRemoval { pod_id: String },
    /// The pod runner begins a run of a pod that is due one.
    BeginRun { pod_id: String, start: RunStart },
    /// All of the caller's containers of a run are running.
    RunRunning { run: u64, now: Timestamp },
    /// A container of a run started.
    ContainerStarted {
        run: u64,
        container: String,
        now: Timestamp,
    },
    /// A container of a run exited.
    ContainerExited {
        run: u64,
        container: String,
        exit_status: u32,
        out_of_memory: bool,
        now: Timestamp,
    },
    /// A run ended, for `reason`, which is one word, such as those that
    /// `docs/reference/internals/records.md` lists.
    EndRun {
        run: u64,
        reason: String,
        message: String,
        now: Timestamp,
    },
    /// The netwall's tables are loaded without a run's pair of addresses.
    FreeAddress { run: u64 },
    /// The netwall's tables are loaded without a block that emptied.
    GiveUpBlock { block: u32 },
    /// An ended run's time is up.
    RemoveRun { run: u64 },
}

/// Everything the worker should have: its config, each namespace's config,
/// and each pod with its spec where the worker lacks it. A pod and a
/// namespace's config that the list does not name are released and dropped.
#[derive(Clone, Debug)]
pub struct AllDesired {
    pub worker_config: Option<WorkerConfig>,
    pub namespace_configs: Vec<NamespaceConfig>,
    pub pods: Vec<Asked>,
    /// What a run that the list begins takes.
    pub start: RunStart,
}

/// A pod the control role asks for, with its filled-in spec where the worker
/// lacks it.
#[derive(Clone, Debug)]
pub struct Asked {
    pub pod: Pod,
    pub spec: Option<PodSpec>,
}

/// The values that a run takes, as it begins, from outside the records.
#[derive(Clone, Debug)]
pub struct RunStart {
    /// The time the run begins.
    pub now: Timestamp,
    /// The version of the wire format that the worker's netshim uses.
    pub netshim_wire_format: u32,
}

/// An action that a stored change asks of the rest of the worker role. They
/// come in the order the change gave them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// A pod's records changed, so its status is sent to the control role.
    PodChanged { pod_id: String },
    /// A run was stored as starting. The pod runner makes its containers.
    StartRun { run: u64 },
    /// A live run is to end. The pod runner stops it, and hands `EndRun` with
    /// `reason`. A stored change may ask for a stop that is already going on.
    StopRun { run: u64, reason: String },
    /// A pod is being removed. Once its live run has ended and its pair is
    /// freed, the pod runner takes down what the pod has, and hands
    /// `FinishRemoval`. A stored change may ask for a removal that is already
    /// going on.
    RemovePod { pod_id: String },
    /// A pod's records are gone, so the control role is told.
    PodGone { pod_id: String },
    /// The worker refused a pod the control role asked for, and stored
    /// nothing of it, so the reason is logged.
    PodRefused { pod_id: String, message: String },
    /// A pod is due a run. The pod runner begins it, after the wait it keeps
    /// for a pod that restarts by itself.
    RunDue { pod_id: String },
    /// A run's records are gone. The worker removes the run's output.
    RunRemoved {
        namespace: String,
        pod: String,
        run: u64,
    },
    /// A block of addresses emptied. The netwall's tables are loaded without
    /// it, and then `GiveUpBlock` is handed.
    BlockEmptied { block: u32 },
    /// The worker's config changed.
    WorkerConfigChanged,
    /// A namespace's config changed.
    NamespaceConfigChanged { namespace: String },
    /// A namespace's config was dropped.
    NamespaceConfigDropped { namespace: String },
    /// A namespace's block of host ids changed, or its config was sent again,
    /// so its status is sent to the control role.
    NamespaceStatusChanged { namespace: String },
}

/// The worker role's reasons for refusing a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerRefusal {
    /// The worker holds no config of the pod's namespace.
    NoNamespace { namespace: String },
    /// The pod names a spec the worker does not hold, and none was sent.
    NoSpec { spec_id: String },
    /// The spec sent is not the one the pod names, or belongs to another pod.
    WrongSpec { spec_id: String },
    /// A record names a value the worker cannot read, such as a name that is
    /// not a DNS label.
    Unreadable { reason: String },
    /// No pod has the id.
    NoSuchPod { pod_id: String },
    /// No run has the number.
    NoSuchRun { run: u64 },
    /// The run has no container with the name.
    NoSuchContainer { run: u64, container: String },
    /// The run has already ended.
    RunEnded { run: u64 },
    /// The run has not ended.
    RunLive { run: u64 },
    /// The run is its pod's latest, which is kept as long as the pod.
    LatestRun { run: u64 },
    /// The pod is not due a run.
    NotDue { pod_id: String },
    /// The pod is not being removed.
    NotRemoving { pod_id: String },
    /// A run of the pod is live or still holds a pair of addresses.
    PodBusy { pod_id: String },
    /// The run still holds a pair of addresses, which the netwall may hold.
    HoldsAddress { run: u64 },
    /// A setting would change from the one `applied` while a run depends on it.
    SettingInUse {
        setting: &'static str,
        applied: String,
    },
}

impl Display for WorkerRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            WorkerRefusal::NoNamespace { namespace } => {
                write!(
                    formatter,
                    "the worker holds no config of the namespace `{namespace}`"
                )
            }
            WorkerRefusal::NoSpec { spec_id } => {
                write!(
                    formatter,
                    "the worker holds no spec `{spec_id}`, and none was sent"
                )
            }
            WorkerRefusal::WrongSpec { spec_id } => write!(
                formatter,
                "the spec `{spec_id}` is not the spec the pod names"
            ),
            WorkerRefusal::Unreadable { reason } => write!(formatter, "{reason}"),
            WorkerRefusal::NoSuchPod { pod_id } => {
                write!(formatter, "no pod has the id `{pod_id}`")
            }
            WorkerRefusal::NoSuchRun { run } => write!(formatter, "no run has the number {run}"),
            WorkerRefusal::NoSuchContainer { run, container } => {
                write!(formatter, "run {run} has no container `{container}`")
            }
            WorkerRefusal::RunEnded { run } => write!(formatter, "run {run} has ended"),
            WorkerRefusal::RunLive { run } => write!(formatter, "run {run} has not ended"),
            WorkerRefusal::LatestRun { run } => {
                write!(formatter, "run {run} is its pod's latest run")
            }
            WorkerRefusal::NotDue { pod_id } => {
                write!(formatter, "the pod `{pod_id}` is not due a run")
            }
            WorkerRefusal::NotRemoving { pod_id } => {
                write!(formatter, "the pod `{pod_id}` is not being removed")
            }
            WorkerRefusal::PodBusy { pod_id } => write!(
                formatter,
                "a run of the pod `{pod_id}` is live or holds a pair of addresses"
            ),
            WorkerRefusal::HoldsAddress { run } => {
                write!(formatter, "run {run} still holds a pair of addresses")
            }
            WorkerRefusal::SettingInUse { setting, applied } => write!(
                formatter,
                "the {setting} cannot change from `{applied}` while a run depends on it"
            ),
        }
    }
}

/// The reason a run ends that a new generation replaced.
pub const REPLACED: &str = "replaced";

/// The reason a run ends that was stopped, or whose pod was released.
pub const STOPPED: &str = "stopped";

/// The reason a run ends that no pair of addresses was free for.
pub const NO_ADDRESS: &str = "no-address";

/// The reason a run ends whose namespace's host ids this worker cannot give.
pub const NO_IDS: &str = "no-ids";

/// The reason a run ends that was starting when pamird stopped.
pub const INTERRUPTED: &str = "interrupted";

/// The reason a run ends that was running, and whose containers were gone
/// at pamird's start.
pub const LOST: &str = "lost";

/// The reason a run ends that was live when the machine restarted.
pub const MACHINE_RESTARTED: &str = "machine-restarted";

/// Decides one change against the state.
pub(super) fn decide(state: &WorkerState, change: WorkerChange) -> Decision<Worker> {
    let mut decided = Decided::default();
    match change {
        WorkerChange::RecordForwarding { was_off } => {
            if state.machine.forwarding_was_off.is_none() {
                let mut machine = state.machine.clone();
                machine.forwarding_was_off = Some(was_off);
                decided.put(WorkerRecord::Machine(machine));
            }
        }
        WorkerChange::ApplySettings {
            address_range,
            uplinks,
            id_range,
        } => apply_settings(state, &mut decided, address_range, uplinks, id_range)?,
        WorkerChange::HoldWorkerConfig(config) => {
            if state.worker_config.as_ref() != Some(&config) {
                decided.put(WorkerRecord::WorkerConfig(config));
                decided.effect(Effect::WorkerConfigChanged);
            }
        }
        WorkerChange::HoldNamespaceConfig(config) => {
            let namespace = config.namespace.clone();
            // A config sent again is answered with the namespace's status, as
            // a pod sent again is, so the control role learns the status if it
            // lacks it.
            if state.namespace_config(&namespace) == Some(&config) {
                decided.effect(Effect::NamespaceStatusChanged { namespace });
            } else {
                give_id_block(state, &mut decided, &namespace);
                decided.put(WorkerRecord::NamespaceConfig(config));
                decided.effect(Effect::NamespaceConfigChanged { namespace });
            }
        }
        WorkerChange::DropNamespaceConfig { namespace } => {
            if state.namespace_config(&namespace).is_some() {
                give_up_id_block(state, &mut decided, &namespace, None);
                decided.remove(WorkerKey::NamespaceConfig(namespace.clone()));
                decided.effect(Effect::NamespaceConfigDropped { namespace });
            }
        }
        WorkerChange::Desire { pod, spec, start } => ask(state, &mut decided, pod, spec, &start),
        WorkerChange::TakeAllDesired(all_desired) => return take_all_desired(state, all_desired),
        WorkerChange::Release { pod_id } => release(state, &mut decided, &pod_id),
        WorkerChange::FinishRemoval { pod_id } => finish_removal(state, &mut decided, &pod_id)?,
        WorkerChange::BeginRun { pod_id, start } => {
            let pod = state.pod(&pod_id).ok_or_else(|| WorkerRefusal::NoSuchPod {
                pod_id: pod_id.clone(),
            })?;
            if !run_due(state, pod) {
                return Err(WorkerRefusal::NotDue { pod_id });
            }
            let spec = held_spec(state, &pod.spec_id)?;
            begin_run(state, &mut decided, pod, spec, &start)?;
            decided.effect(Effect::PodChanged { pod_id });
        }
        WorkerChange::RunRunning { run, now } => {
            let mut record = live(state, run)?.clone();
            record.state = PodRunState::Running.into();
            record.running_at = Some(now);
            decided.changed_run(record);
        }
        WorkerChange::ContainerStarted {
            run,
            container,
            now,
        } => {
            let mut record = live(state, run)?.clone();
            let started = container_of(&mut record, &container)?;
            started.state = PodRunContainerState::Running.into();
            started.starts = started.starts.saturating_add(1);
            started.started_at = Some(now);
            started.exited_at = None;
            started.exit_status = None;
            started.out_of_memory = false;
            decided.changed_run(record);
        }
        WorkerChange::ContainerExited {
            run,
            container,
            exit_status,
            out_of_memory,
            now,
        } => {
            let mut record = live(state, run)?.clone();
            let exited = container_of(&mut record, &container)?;
            exited.state = PodRunContainerState::Exited.into();
            exited.exit_status = Some(exit_status);
            exited.out_of_memory = out_of_memory;
            exited.exited_at = Some(now);
            decided.changed_run(record);
        }
        WorkerChange::EndRun {
            run,
            reason,
            message,
            now,
        } => end_run(state, &mut decided, run, reason, message, now)?,
        WorkerChange::FreeAddress { run } => free_address(state, &mut decided, run)?,
        WorkerChange::GiveUpBlock { block } => {
            if state
                .address_blocks
                .get(&block)
                .is_some_and(|held| held.releasing)
            {
                decided.remove(WorkerKey::AddressBlock(block));
            }
        }
        WorkerChange::RemoveRun { run } => remove_run(state, &mut decided, run)?,
    }
    Ok((decided.effects, decided.writes))
}

/// The writes and effects of one change, as it is decided.
#[derive(Default)]
struct Decided {
    writes: Vec<Write<WorkerRecord>>,
    effects: Vec<Effect>,
}

impl Decided {
    fn put(&mut self, record: WorkerRecord) {
        self.writes.push(Write::Put(record));
    }

    fn remove(&mut self, key: WorkerKey) {
        self.writes.push(Write::Remove(key));
    }

    fn effect(&mut self, effect: Effect) {
        if !self.effects.contains(&effect) {
            self.effects.push(effect);
        }
    }

    /// Takes the writes and effects of a part of the change decided apart.
    fn extend(&mut self, part: Decided) {
        self.writes.extend(part.writes);
        for effect in part.effects {
            self.effect(effect);
        }
    }

    /// Puts a run that changed, and tells the control role of its pod.
    fn changed_run(&mut self, run: PodRun) {
        let pod_id = run.pod_id.clone();
        self.put(WorkerRecord::PodRun(run));
        self.effect(Effect::PodChanged { pod_id });
    }
}

/// Records the settings the worker applied, unless a live run depends on one
/// that changes: a run that holds a pair of addresses on the address range,
/// and a run that maps a block of host ids on the range of host ids.
fn apply_settings(
    state: &WorkerState,
    decided: &mut Decided,
    address_range: String,
    uplinks: String,
    id_range: String,
) -> Result<(), WorkerRefusal> {
    let machine = &state.machine;
    let readdressed =
        !machine.applied_address_range.is_empty() && machine.applied_address_range != address_range;
    if readdressed
        && state
            .runs
            .values()
            .any(|run| is_live(run) && run.address.is_some())
    {
        return Err(WorkerRefusal::SettingInUse {
            setting: "address range",
            applied: machine.applied_address_range.clone(),
        });
    }
    if !machine.applied_id_range.is_empty()
        && machine.applied_id_range != id_range
        && !state.held_id_blocks.is_empty()
    {
        return Err(WorkerRefusal::SettingInUse {
            setting: "range of host ids",
            applied: machine.applied_id_range.clone(),
        });
    }
    if readdressed {
        free_every_address(state, decided);
    }
    if machine.applied_id_range != id_range
        && let Ok(range) = IdRange::from_str(&id_range)
    {
        settle_id_blocks(state, decided, range);
    }
    let mut applied = machine.clone();
    applied.applied_address_range = address_range;
    applied.applied_uplinks = uplinks;
    applied.applied_id_range = id_range;
    if &applied != machine {
        decided.put(WorkerRecord::Machine(applied));
    }
    Ok(())
}

/// The worker's rule for a pod the control role asks for, where a refusal
/// stores nothing of the pod and is an effect, so that a list is not refused
/// for one pod. The control role asks for the pod again at the next full sync.
/// A refusal follows from a change before it that was not stored, from a pod
/// whose removal ended after the control role listed it, or from a bug.
fn ask(
    state: &WorkerState,
    decided: &mut Decided,
    pod: Pod,
    spec: Option<PodSpec>,
    start: &RunStart,
) {
    let pod_id = pod.id.clone();
    let mut asked = Decided::default();
    match desire(state, &mut asked, pod, spec, start) {
        Ok(()) => decided.extend(asked),
        Err(refusal) => decided.effect(Effect::PodRefused {
            pod_id,
            message: refusal.to_string(),
        }),
    }
}

/// Everything the control role lists, as one change: each namespace's config
/// it does not name dropped, the configs it names held, each pod it names
/// asked for, and then each pod it does not name released. The drops come
/// first, so that a block of host ids they free is free for the namespaces
/// held and the runs their pods begin.
fn take_all_desired(state: &WorkerState, all_desired: AllDesired) -> Decision<Worker> {
    let named_pods: BTreeSet<&str> = all_desired
        .pods
        .iter()
        .map(|asked| asked.pod.id.as_str())
        .collect();
    let named_namespaces: BTreeSet<&str> = all_desired
        .namespace_configs
        .iter()
        .map(|config| config.namespace.as_str())
        .collect();
    let released: Vec<WorkerChange> = state
        .pods()
        .values()
        .filter(|pod| !named_pods.contains(pod.id.as_str()))
        .map(|pod| WorkerChange::Release {
            pod_id: pod.id.clone(),
        })
        .collect();
    let dropped: Vec<WorkerChange> = state
        .namespace_configs()
        .keys()
        .filter(|namespace| !named_namespaces.contains(namespace.as_str()))
        .map(|namespace| WorkerChange::DropNamespaceConfig {
            namespace: namespace.clone(),
        })
        .collect();
    let start = all_desired.start;
    let changes = dropped
        .into_iter()
        .chain(
            all_desired
                .worker_config
                .map(WorkerChange::HoldWorkerConfig),
        )
        .chain(
            all_desired
                .namespace_configs
                .into_iter()
                .map(WorkerChange::HoldNamespaceConfig),
        )
        .chain(
            all_desired
                .pods
                .into_iter()
                .map(|asked| WorkerChange::Desire {
                    pod: asked.pod,
                    spec: asked.spec,
                    start: start.clone(),
                }),
        )
        .chain(released)
        .collect();
    in_turn::<Worker, Effect, Effect>(state, changes, Effect::clone)
}

/// The worker's rule for a pod the control role says the worker should have. An
/// earlier pod with its name, which the control role then does not know, is
/// removed, and the pod's first run waits until that is done.
fn desire(
    state: &WorkerState,
    decided: &mut Decided,
    pod: Pod,
    spec: Option<PodSpec>,
    start: &RunStart,
) -> Result<(), WorkerRefusal> {
    let readable = match pod.desired_state() {
        DesiredState::Running | DesiredState::Stopped => pod.manager() != Manager::Unspecified,
        // The control role never sends a pod as being removed: it sends the
        // pod's removal.
        DesiredState::Unspecified | DesiredState::Removed => false,
    };
    if !readable {
        return Err(WorkerRefusal::Unreadable {
            reason: format!(
                "the pod `{}` has no desired state it may be sent with, or no manager",
                PodKey::of(&pod).text()
            ),
        });
    }
    if state.namespace_config(&pod.namespace).is_none() {
        return Err(WorkerRefusal::NoNamespace {
            namespace: pod.namespace,
        });
    }
    if let Some(spec) = &spec
        && (spec.id != pod.spec_id || spec.pod_id != pod.id)
    {
        return Err(WorkerRefusal::WrongSpec {
            spec_id: spec.id.clone(),
        });
    }
    let pod_id = pod.id.clone();
    let held = state.pod(&pod.id);
    if let Some(held) = held
        && (held.desired_state() == DesiredState::Removed || pod.generation < held.generation)
    {
        decided.effect(Effect::PodChanged { pod_id });
        return Ok(());
    }
    let spec = spec_to_run(state, &pod, spec)?;
    for earlier in state.pods_named(&PodKey::of(&pod)) {
        if earlier.id != pod.id && earlier.desired_state() != DesiredState::Removed {
            release(state, decided, &earlier.id);
        }
    }
    let live = live_run(state, &pod.id);
    let changed = match held {
        None => true,
        Some(held) if pod.generation > held.generation => {
            // A spec that the pod named and no run ran is named by nothing
            // once the pod names another.
            if held.spec_id != pod.spec_id
                && !state
                    .runs_of(&pod.id)
                    .any(|run| run.spec_id == held.spec_id)
            {
                decided.remove(WorkerKey::PodSpec(held.spec_id.clone()));
            }
            if let Some(run) = live {
                decided.effect(Effect::StopRun {
                    run: run.number,
                    reason: REPLACED.to_owned(),
                });
            }
            true
        }
        Some(held) if pod.desired_state != held.desired_state => {
            if let Some(run) = live
                && pod.desired_state() == DesiredState::Stopped
            {
                decided.effect(Effect::StopRun {
                    run: run.number,
                    reason: STOPPED.to_owned(),
                });
            }
            true
        }
        Some(_) => false,
    };
    // Each change to the pod's record ends in one step: where the pod now has
    // no live run and is due one, it begins one. A statement sent again
    // changes nothing, so a run that waits between restarts is not begun
    // early.
    if changed {
        if state.spec(&spec.id).is_none() {
            decided.put(WorkerRecord::PodSpec(spec.clone()));
        }
        decided.put(WorkerRecord::Pod(pod.clone()));
        if live.is_none() && due(state, &pod, &spec, None) {
            begin_run(state, decided, &pod, &spec, start)?;
        }
    }
    decided.effect(Effect::PodChanged { pod_id });
    Ok(())
}

/// The spec a pod is to run: the one the worker holds, or else the one sent.
fn spec_to_run(
    state: &WorkerState,
    pod: &Pod,
    sent: Option<PodSpec>,
) -> Result<PodSpec, WorkerRefusal> {
    if let Some(held) = state.spec(&pod.spec_id) {
        return Ok(held.clone());
    }
    sent.ok_or_else(|| WorkerRefusal::NoSpec {
        spec_id: pod.spec_id.clone(),
    })
}

/// The spec with the id `spec_id`, which the worker holds.
fn held_spec<'state>(
    state: &'state WorkerState,
    spec_id: &str,
) -> Result<&'state PodSpec, WorkerRefusal> {
    state.spec(spec_id).ok_or_else(|| WorkerRefusal::NoSpec {
        spec_id: spec_id.to_owned(),
    })
}

/// Stores a new run of `pod` as starting, with its number taken from the
/// machine's counter and, for an `internet` pod, a pair of addresses taken as
/// the netwall's blocks give them. A run that this worker cannot give its
/// namespace's host ids, or a pair of addresses, is stored as ended, with the
/// reason, and a pod that restarts by itself is due another.
fn begin_run(
    state: &WorkerState,
    decided: &mut Decided,
    pod: &Pod,
    spec: &PodSpec,
    start: &RunStart,
) -> Result<(), WorkerRefusal> {
    let mut machine = state.machine.clone();
    let number = machine.next_run_number.max(1);
    machine.next_run_number = number.saturating_add(1);
    // A pod that runs as the host's users maps no ids, so it takes neither
    // the namespace's block nor its workload user.
    let id_block = if spec.host_users {
        None
    } else {
        state.id_block_of(&pod.namespace)
    };
    let mut cannot = namespace_status(state, &pod.namespace)
        .filter(|status| !spec.host_users && !status.problems.is_empty())
        .map(|status| (NO_IDS, status.problems.join("; ")));
    let address = if cannot.is_none() && spec.network() == NetworkMode::Internet {
        let pair = take_pair(state, decided, &mut machine, &pod.namespace)?;
        if pair.is_none() {
            cannot = Some((
                NO_ADDRESS,
                format!(
                    "no pair of addresses is free for the namespace `{}`",
                    pod.namespace
                ),
            ));
        }
        pair
    } else {
        None
    };
    decided.put(WorkerRecord::Machine(machine));
    let netshim = has_netshim(spec);
    let containers = netshim
        .then(|| NETSHIM.to_owned())
        .into_iter()
        .chain(
            spec.containers
                .iter()
                .map(|container| container.name.clone()),
        )
        .map(|name| PodRunContainer {
            name,
            state: PodRunContainerState::Created.into(),
            ..PodRunContainer::default()
        })
        .collect();
    let mut run = PodRun {
        number,
        pod_id: pod.id.clone(),
        generation: pod.generation,
        spec_id: spec.id.clone(),
        state: PodRunState::Starting.into(),
        began_at: Some(start.now),
        netshim_wire_format: netshim.then_some(start.netshim_wire_format),
        address,
        containers,
        id_block,
        ..PodRun::default()
    };
    match cannot {
        None => decided.effect(Effect::StartRun { run: number }),
        Some((reason, message)) => {
            run.set_state(PodRunState::Ended);
            run.ended_at = Some(start.now);
            run.end_reason = reason.to_owned();
            run.end_message = message;
            match spec.restart() {
                RestartPolicy::Always => decided.effect(Effect::RunDue {
                    pod_id: pod.id.clone(),
                }),
                RestartPolicy::Never | RestartPolicy::Unspecified => {}
            }
        }
    }
    decided.put(WorkerRecord::PodRun(run));
    Ok(())
}

/// The range of host ids the worker applied, where it has applied one.
fn applied_id_range(state: &WorkerState) -> Option<IdRange> {
    IdRange::from_str(&state.machine.applied_id_range).ok()
}

/// The lowest number of a block in `range` that `taken` says no namespace
/// holds.
fn lowest_free(range: IdRange, taken: impl Fn(u32) -> bool) -> Option<u32> {
    range.blocks().find(|number| !taken(*number))
}

/// Records that `namespace` holds the block of host ids numbered `number`.
fn put_id_block(decided: &mut Decided, namespace: &str, number: u32) {
    decided.put(WorkerRecord::IdBlock(IdBlock {
        number,
        namespace: namespace.to_owned(),
    }));
}

/// Gives `namespace` the lowest block of host ids in the applied range that
/// no namespace holds, where it holds none. A namespace whose config was
/// dropped while a run still maps its block keeps that block when its config
/// comes again. Where the range has no block free, or no range is applied
/// yet, the namespace holds none, and gets the next block given up, or one
/// once a range is applied.
fn give_id_block(state: &WorkerState, decided: &mut Decided, namespace: &str) {
    if state.id_block_of(namespace).is_none()
        && let Some(range) = applied_id_range(state)
        && let Some(number) = lowest_free(range, |number| state.id_blocks().contains_key(&number))
    {
        put_id_block(decided, namespace, number);
    }
}

/// Gives up the block of host ids of `namespace`, whose config the worker
/// holds no longer, where no live run maps it but the run numbered `ended`,
/// which the change ends. The block goes at once to the first namespace, by
/// name, whose config the worker holds and that holds no block, and its
/// status is sent again.
fn give_up_id_block(
    state: &WorkerState,
    decided: &mut Decided,
    namespace: &str,
    ended: Option<u64>,
) {
    let Some(number) = state.id_block_of(namespace) else {
        return;
    };
    if !state.runs_mapping(number).all(|run| Some(run) == ended) {
        return;
    }
    decided.remove(WorkerKey::IdBlock(number));
    if let Some(waiting) = state
        .namespace_configs()
        .keys()
        .find(|other| state.id_block_of(other).is_none())
    {
        put_id_block(decided, waiting, number);
        decided.effect(Effect::NamespaceStatusChanged {
            namespace: waiting.clone(),
        });
    }
}

/// Gives each namespace whose config the worker holds a block in `range`, a
/// range of host ids newly applied: a namespace keeps a block that the range
/// holds, and one whose block it does not hold takes the lowest free, by the
/// namespace's name. The status of each namespace whose block changed is
/// sent again. No live run maps a block while the range changes.
fn settle_id_blocks(state: &WorkerState, decided: &mut Decided, range: IdRange) {
    let mut taken: BTreeSet<u32> = state
        .id_blocks()
        .keys()
        .copied()
        .filter(|number| range.blocks().contains(number))
        .collect();
    for namespace in state.namespace_configs().keys() {
        let held = state.id_block_of(namespace);
        if held.is_some_and(|number| taken.contains(&number)) {
            continue;
        }
        let free = lowest_free(range, |number| taken.contains(&number));
        if held.is_none() && free.is_none() {
            continue;
        }
        if let Some(held) = held {
            decided.remove(WorkerKey::IdBlock(held));
        }
        if let Some(number) = free {
            taken.insert(number);
            put_id_block(decided, namespace, number);
        }
        decided.effect(Effect::NamespaceStatusChanged {
            namespace: namespace.clone(),
        });
    }
}

/// The blocks of addresses as the netwall keeps them, from the records.
fn blocks(state: &WorkerState) -> Result<Blocks, WorkerRefusal> {
    let mut blocks = BTreeMap::new();
    for (number, block) in &state.address_blocks {
        let held = state
            .held_pairs(*number)
            .into_iter()
            .flatten()
            .map(|pair| pair_number(*pair))
            .collect::<Result<BTreeSet<PairNumber>, WorkerRefusal>>()?;
        blocks.insert(
            block_number(*number)?,
            Block {
                namespace: namespace(&block.namespace)?,
                last_pair: block.last_pair.map(pair_number).transpose()?,
                held,
                taken: block.sequence,
                releasing: block.releasing,
            },
        );
    }
    Ok(Blocks {
        blocks,
        last_block: state
            .machine
            .last_address_block
            .map(block_number)
            .transpose()?,
        blocks_taken: state.machine.address_blocks_taken,
    })
}

/// Takes a pair of addresses for a run of a pod of `namespace_name`, and puts
/// the block it came from, and the machine's counters into `machine`. It is
/// none where every block is held and full.
fn take_pair(
    state: &WorkerState,
    decided: &mut Decided,
    machine: &mut Machine,
    namespace_name: &str,
) -> Result<Option<AddressPair>, WorkerRefusal> {
    let mut blocks = blocks(state)?;
    let Some(taken) = blocks.take(&namespace(namespace_name)?) else {
        return Ok(None);
    };
    let number = u32::from(taken.block.get());
    if let Some(block) = blocks.blocks.get(&taken.block) {
        decided.put(WorkerRecord::AddressBlock(AddressBlock {
            number,
            namespace: namespace_name.to_owned(),
            last_pair: block.last_pair.map(|pair| u32::from(pair.get())),
            sequence: block.taken,
            releasing: block.releasing,
        }));
    }
    machine.address_blocks_taken = blocks.blocks_taken;
    machine.last_address_block = blocks.last_block.map(|block| u32::from(block.get()));
    Ok(Some(AddressPair {
        block: number,
        pair: u32::from(taken.pair.get()),
    }))
}

/// Frees a run's pair of addresses, and marks its block as being given up
/// where no run holds a pair in it now.
fn free_address(state: &WorkerState, decided: &mut Decided, run: u64) -> Result<(), WorkerRefusal> {
    let record = state.run(run).ok_or(WorkerRefusal::NoSuchRun { run })?;
    let Some(address) = record.address else {
        return Ok(());
    };
    if is_live(record) {
        return Err(WorkerRefusal::RunLive { run });
    }
    let pod = state
        .pod(&record.pod_id)
        .ok_or_else(|| WorkerRefusal::NoSuchPod {
            pod_id: record.pod_id.clone(),
        })?;
    let mut blocks = blocks(state)?;
    let emptied = blocks.free(
        &namespace(&pod.namespace)?,
        block_number(address.block)?,
        pair_number(address.pair)?,
    );
    let mut freed = record.clone();
    freed.address = None;
    decided.changed_run(freed);
    if let Some(block) = emptied
        && let Some(held) = state.address_blocks.get(&u32::from(block.get()))
    {
        let mut releasing = held.clone();
        releasing.releasing = true;
        decided.put(WorkerRecord::AddressBlock(releasing));
        decided.effect(Effect::BlockEmptied {
            block: u32::from(block.get()),
        });
    }
    Ok(())
}

/// Frees the pair of every run, each of which has ended, and gives up every
/// block of addresses, where the address range changes. An ended run keeps
/// its pair until the netwall's tables are loaded without it, so that no pod
/// is given an address that a rule still names. No two ranges share an
/// address, so no pod in the new range is given an address of the old one.
fn free_every_address(state: &WorkerState, decided: &mut Decided) {
    for run in state.runs.values().filter(|run| run.address.is_some()) {
        let mut freed = run.clone();
        freed.address = None;
        decided.changed_run(freed);
    }
    for block in state.address_blocks.keys() {
        decided.remove(WorkerKey::AddressBlock(*block));
    }
}

/// Ends a live run, and says whether its pod is now due another. A container
/// still recorded as running exited with the run, with no exit status, since
/// the worker did not see it exit.
fn end_run(
    state: &WorkerState,
    decided: &mut Decided,
    run: u64,
    reason: String,
    message: String,
    now: Timestamp,
) -> Result<(), WorkerRefusal> {
    let mut record = live(state, run)?.clone();
    record.state = PodRunState::Ended.into();
    record.ended_at = Some(now);
    record.end_reason = cut(reason, END_MESSAGE_BYTES);
    record.end_message = cut(message, END_MESSAGE_BYTES);
    for container in &mut record.containers {
        if container.state() == PodRunContainerState::Running {
            container.set_state(PodRunContainerState::Exited);
            container.exited_at = Some(now);
        }
    }
    let pod_id = record.pod_id.clone();
    let id_block = record.id_block;
    decided.changed_run(record);
    if let Some(block) = id_block
        && let Some(held) = state.id_blocks().get(&block)
        && state.namespace_config(&held.namespace).is_none()
    {
        give_up_id_block(state, decided, &held.namespace, Some(run));
    }
    if let Some(pod) = state.pod(&pod_id)
        && let Some(spec) = state.spec(&pod.spec_id)
        && due(state, pod, spec, Some(run))
    {
        decided.effect(Effect::RunDue { pod_id });
    }
    Ok(())
}

/// The worker's rule for a pod the control role asks for no longer: it is
/// stored as being removed, its live run is stopped, and the pod runner takes
/// down what it has. A pod the worker does not have is already gone.
fn release(state: &WorkerState, decided: &mut Decided, pod_id: &str) {
    let Some(pod) = state.pod(pod_id) else {
        decided.effect(Effect::PodGone {
            pod_id: pod_id.to_owned(),
        });
        return;
    };
    if pod.desired_state() != DesiredState::Removed {
        let mut removing = pod.clone();
        removing.set_desired_state(DesiredState::Removed);
        decided.put(WorkerRecord::Pod(removing));
        decided.effect(Effect::PodChanged {
            pod_id: pod_id.to_owned(),
        });
    }
    if let Some(run) = live_run(state, pod_id) {
        decided.effect(Effect::StopRun {
            run: run.number,
            reason: STOPPED.to_owned(),
        });
    }
    decided.effect(Effect::RemovePod {
        pod_id: pod_id.to_owned(),
    });
}

/// Removes the records of a pod being removed, once no run of it is live or
/// holds a pair of addresses. A new pod with its name is then due the run that
/// waited for this.
fn finish_removal(
    state: &WorkerState,
    decided: &mut Decided,
    pod_id: &str,
) -> Result<(), WorkerRefusal> {
    let pod = state.pod(pod_id).ok_or_else(|| WorkerRefusal::NoSuchPod {
        pod_id: pod_id.to_owned(),
    })?;
    if pod.desired_state() != DesiredState::Removed {
        return Err(WorkerRefusal::NotRemoving {
            pod_id: pod_id.to_owned(),
        });
    }
    if state
        .runs_of(pod_id)
        .any(|run| is_live(run) || run.address.is_some())
    {
        return Err(WorkerRefusal::PodBusy {
            pod_id: pod_id.to_owned(),
        });
    }
    for run in state.runs_of(pod_id) {
        decided.remove(WorkerKey::PodRun(run.number));
        decided.effect(Effect::RunRemoved {
            namespace: pod.namespace.clone(),
            pod: pod.name.clone(),
            run: run.number,
        });
    }
    for spec in state.specs_of(pod_id) {
        decided.remove(WorkerKey::PodSpec(spec.id.clone()));
    }
    decided.remove(WorkerKey::Pod(pod_id.to_owned()));
    decided.effect(Effect::PodGone {
        pod_id: pod_id.to_owned(),
    });
    let mut left = state.clone();
    for write in &decided.writes {
        left.apply(write);
    }
    if let Some(next) = left
        .pods_named(&PodKey::of(pod))
        .find(|next| run_due(&left, next))
    {
        decided.effect(Effect::RunDue {
            pod_id: next.id.clone(),
        });
    }
    Ok(())
}

/// Removes an ended run that is not its pod's latest, and the spec it ran
/// with where no other run and not the pod names it.
fn remove_run(state: &WorkerState, decided: &mut Decided, run: u64) -> Result<(), WorkerRefusal> {
    let record = state.run(run).ok_or(WorkerRefusal::NoSuchRun { run })?;
    removable(state, record)?;
    let pod = state
        .pod(&record.pod_id)
        .ok_or_else(|| WorkerRefusal::NoSuchPod {
            pod_id: record.pod_id.clone(),
        })?;
    decided.remove(WorkerKey::PodRun(run));
    let named_elsewhere = pod.spec_id == record.spec_id
        || state
            .runs_of(&record.pod_id)
            .any(|other| other.number != run && other.spec_id == record.spec_id);
    if !named_elsewhere {
        decided.remove(WorkerKey::PodSpec(record.spec_id.clone()));
    }
    decided.effect(Effect::RunRemoved {
        namespace: pod.namespace.clone(),
        pod: pod.name.clone(),
        run,
    });
    Ok(())
}

/// The run numbered `run`, which has to be live.
fn live(state: &WorkerState, run: u64) -> Result<&PodRun, WorkerRefusal> {
    let record = state.run(run).ok_or(WorkerRefusal::NoSuchRun { run })?;
    if !is_live(record) {
        return Err(WorkerRefusal::RunEnded { run });
    }
    Ok(record)
}

/// The container of `run` named `name`.
fn container_of<'run>(
    run: &'run mut PodRun,
    name: &str,
) -> Result<&'run mut PodRunContainer, WorkerRefusal> {
    let number = run.number;
    run.containers
        .iter_mut()
        .find(|container| container.name == name)
        .ok_or_else(|| WorkerRefusal::NoSuchContainer {
            run: number,
            container: name.to_owned(),
        })
}

fn namespace(name: &str) -> Result<Namespace, WorkerRefusal> {
    Namespace::from_str(name).map_err(|error| WorkerRefusal::Unreadable {
        reason: format!("`{name}` is no namespace's name: {error}"),
    })
}

fn block_number(number: u32) -> Result<BlockNumber, WorkerRefusal> {
    u8::try_from(number)
        .ok()
        .and_then(BlockNumber::new)
        .ok_or_else(|| WorkerRefusal::Unreadable {
            reason: format!("{number} is no block's number"),
        })
}

fn pair_number(number: u32) -> Result<PairNumber, WorkerRefusal> {
    u8::try_from(number)
        .ok()
        .and_then(PairNumber::new)
        .ok_or_else(|| WorkerRefusal::Unreadable {
            reason: format!("{number} is no pair's number"),
        })
}
