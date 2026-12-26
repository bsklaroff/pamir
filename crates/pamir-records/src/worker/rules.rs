//! The worker role's plain functions of its state: whether a pod is due a
//! run, the statuses it sends the control role, the next run whose time is
//! up, and what pamird's start does with the runs it finds.

use std::{collections::BTreeSet, str::FromStr};

use pamir_netwall::IdRange;
use prost_types::{Duration, Timestamp};

use super::{
    WorkerChange, WorkerRefusal, WorkerState,
    decide::{INTERRUPTED, LOST, MACHINE_RESTARTED, REPLACED, STOPPED},
};
use crate::shared::{
    PodKey, compare_times, later,
    schema::{
        DesiredState, NamespaceStatus, Pod, PodRun, PodRunState, PodSpec, PodStatus, RestartPolicy,
        WorkerStatus,
    },
};

/// How long an ended run is kept where its namespace's config gives no time.
const ENDED_RUN_RETENTION: Duration = Duration {
    seconds: 60 * 60,
    nanos: 0,
};

/// Whether a run is starting or running.
pub fn is_live(run: &PodRun) -> bool {
    match run.state() {
        PodRunState::Starting | PodRunState::Running => true,
        PodRunState::Ended | PodRunState::Unspecified => false,
    }
}

/// Whether `run` may be removed: it holds no pair of addresses, it is not its
/// pod's latest, and its pod is there. A run that is not its pod's latest has
/// ended, since a pod has one live run at most, its latest. The index of
/// what the retention sweep removes and the removal itself both ask this, so
/// the sweep never hands a removal that is refused.
pub(super) fn removable(state: &WorkerState, run: &PodRun) -> Result<(), WorkerRefusal> {
    let number = run.number;
    if run.address.is_some() {
        return Err(WorkerRefusal::HoldsAddress { run: number });
    }
    if state
        .latest_run(&run.pod_id)
        .is_some_and(|latest| latest.number == number)
    {
        return Err(WorkerRefusal::LatestRun { run: number });
    }
    if state.pod(&run.pod_id).is_none() {
        return Err(WorkerRefusal::NoSuchPod {
            pod_id: run.pod_id.clone(),
        });
    }
    Ok(())
}

/// The live run of the pod with the id `pod_id`, if it has one.
pub fn live_run<'state>(state: &'state WorkerState, pod_id: &str) -> Option<&'state PodRun> {
    state.runs_of(pod_id).find(|run| is_live(run))
}

/// Whether `pod` is due a run: it is to be running, and no run of it is live.
/// A pod that restarts by itself is then always due one, after its wait. A
/// pod that does not is due one only where no run of its generation exists,
/// so a start sent twice starts one run. No pod is due one while the worker
/// has another pod with its name, since files on the host carry the name.
pub fn run_due(state: &WorkerState, pod: &Pod) -> bool {
    state
        .spec(&pod.spec_id)
        .is_some_and(|spec| due(state, pod, spec, None))
}

/// [`run_due`], for `pod` run from `spec`, as it is once the run numbered
/// `ended` has ended, where a change ends one.
pub(super) fn due(state: &WorkerState, pod: &Pod, spec: &PodSpec, ended: Option<u64>) -> bool {
    if pod.desired_state() != DesiredState::Running {
        return false;
    }
    if state
        .pods_named(&PodKey::of(pod))
        .any(|other| other.id != pod.id)
    {
        return false;
    }
    if state
        .runs_of(&pod.id)
        .any(|run| is_live(run) && Some(run.number) != ended)
    {
        return false;
    }
    match spec.restart() {
        RestartPolicy::Always => true,
        RestartPolicy::Never | RestartPolicy::Unspecified => !state
            .runs_of(&pod.id)
            .any(|run| run.generation == pod.generation),
    }
}

/// The status of the pod with the id `pod_id`, as the worker sends it, with
/// what the pod runner holds in memory: until when a pod that restarts by
/// itself waits, and the relay's reason for no longer carrying the run, where
/// it gave one.
pub fn pod_status(
    state: &WorkerState,
    pod_id: &str,
    waiting_until: Option<Timestamp>,
    relay_failure: Option<String>,
) -> Option<PodStatus> {
    let pod = state.pod(pod_id)?;
    Some(PodStatus {
        pod_id: pod.id.clone(),
        generation: pod.generation,
        desired_state: pod.desired_state,
        spec_id: pod.spec_id.clone(),
        run: state.latest_run(pod_id).cloned(),
        relay_failure: relay_failure.unwrap_or_default(),
        waiting_until,
    })
}

/// The status of a namespace's config on the worker, with the block of host
/// ids the worker gave it and the problems the records show: no block free in
/// the worker's range, and a workload user whose host ids are inside the
/// range. A worker that has applied no range yet says so.
pub fn namespace_status(state: &WorkerState, namespace: &str) -> Option<NamespaceStatus> {
    let config = state.namespace_config(namespace)?;
    let id_block = state.id_block_of(namespace);
    let mut problems = Vec::new();
    let applied = &state.machine().applied_id_range;
    match IdRange::from_str(applied) {
        Err(_) if applied.is_empty() => {
            problems.push("this worker has applied no range of host ids".to_owned());
        }
        Ok(range) => {
            if id_block.is_none() {
                problems.push(format!(
                    "this worker's range of host ids, {range}, has no block free for the \
                     namespace"
                ));
            }
            if let Some(user) = &config.workload_user {
                for (kind, id) in [("uid", user.host_uid), ("gid", user.host_gid)] {
                    if range.holds(id) {
                        problems.push(format!(
                            "the workload user's host {kind}, {id}, is inside this worker's \
                             range of host ids, {range}"
                        ));
                    }
                }
            }
        }
        Err(error) => problems.push(format!("this worker has no range of host ids: {error}")),
    }
    Some(NamespaceStatus {
        namespace: config.namespace.clone(),
        namespace_id: config.id.clone(),
        generation: config.generation,
        problems,
        id_block,
    })
}

/// The status of the worker, as the records give it: the generation of the
/// config it holds. The caller adds the relay's answer about the published
/// ports, which is not in the records.
pub fn worker_status(state: &WorkerState) -> WorkerStatus {
    WorkerStatus {
        generation: state.worker_config().map_or(0, |config| config.generation),
        problems: Vec::new(),
        ports_answered: false,
        unbound_ports: Vec::new(),
    }
}

/// The ended run whose time is up first, and that time: an ended run that is
/// not its pod's latest, and holds no pair of addresses, is kept for its
/// namespace's time after its end, an hour where the namespace gives none.
/// It reads the first run of each namespace in the state's index.
pub fn next_run_removal(state: &WorkerState) -> Option<(u64, Timestamp)> {
    state
        .removable_runs()
        .iter()
        .filter_map(|(namespace, runs)| {
            let &(seconds, nanos, run) = runs.get_min()?;
            let retention = state
                .namespace_config(namespace)
                .and_then(|config| config.ended_run_retention)
                .unwrap_or(ENDED_RUN_RETENTION);
            Some((run, later(&Timestamp { seconds, nanos }, &retention)))
        })
        .min_by(|(_, one), (_, other)| compare_times(one, other))
}

/// The work that pamird's start does with the worker's records.
#[derive(Clone, Debug, Default)]
pub struct StartPlan {
    /// The changes to hand the store, in order: each run that was live and of
    /// which no container runs now, ended with its reason.
    pub changes: Vec<WorkerChange>,
    /// The live runs whose containers are running, which the pod runner takes
    /// up as they are.
    pub taken_up: Vec<u64>,
    /// The live runs with a container running that are to end, each with its
    /// reason: the pod is to be stopped or removed, or is at a newer
    /// generation, or pamird stopped while the run was starting. The pod runner
    /// stops each, and hands `EndRun` once no container of it runs, since the
    /// run's host ids and addresses are free from then on.
    pub stopping: Vec<(u64, &'static str)>,
    /// The runs that hold a pair of addresses and had ended before pamird
    /// stopped, or are ended by `changes`. The pod runner hands `FreeAddress`
    /// for each, once the changes are stored and the netwall's tables are
    /// loaded without it.
    pub freeing: Vec<u64>,
    /// The blocks of addresses that were being given up. The pod runner hands
    /// `GiveUpBlock` for each, once the tables are loaded without it.
    pub giving_up: Vec<u32>,
    /// The pods being removed, whose removal the pod runner goes on with.
    pub removals: Vec<String>,
    /// The pods with no live run that are due one. A pod whose live run a
    /// change ends is said due by that change.
    pub due: Vec<String>,
}

/// The plan of pamird's start for each run its records show as live, given
/// `running`, every run that has a container that containerd lists as
/// running, and whether the machine restarted since pamird last ran. After a
/// restart of the machine every live run died with it. Otherwise a run that
/// was starting was cut by pamird's stop, and a running run of which no
/// container runs was lost. No run is ended while a container of it runs.
pub fn start_plan(
    state: &WorkerState,
    running: &BTreeSet<u64>,
    machine_restarted: bool,
    now: Timestamp,
) -> StartPlan {
    let mut plan = StartPlan {
        freeing: state
            .runs()
            .values()
            .filter(|run| !is_live(run) && run.address.is_some())
            .map(|run| run.number)
            .collect(),
        giving_up: state
            .address_blocks()
            .values()
            .filter(|block| block.releasing)
            .map(|block| block.number)
            .collect(),
        ..StartPlan::default()
    };
    for run in state.runs().values().filter(|run| is_live(run)) {
        if !machine_restarted && running.contains(&run.number) {
            let pod = state.pod(&run.pod_id);
            let reason = if pod.is_some_and(|pod| pod.desired_state() != DesiredState::Running) {
                Some(STOPPED)
            } else if pod.is_some_and(|pod| pod.generation > run.generation) {
                Some(REPLACED)
            } else if run.state() == PodRunState::Starting {
                Some(INTERRUPTED)
            } else {
                None
            };
            match reason {
                Some(reason) => plan.stopping.push((run.number, reason)),
                None => plan.taken_up.push(run.number),
            }
            continue;
        }
        let reason = match run.state() {
            PodRunState::Starting | PodRunState::Running if machine_restarted => MACHINE_RESTARTED,
            PodRunState::Starting => INTERRUPTED,
            PodRunState::Running | PodRunState::Ended | PodRunState::Unspecified => LOST,
        };
        plan.changes.push(WorkerChange::EndRun {
            run: run.number,
            reason: reason.to_owned(),
            message: String::new(),
            now,
        });
        if run.address.is_some() {
            plan.freeing.push(run.number);
        }
    }
    for pod in state.pods().values() {
        if pod.desired_state() == DesiredState::Removed {
            plan.removals.push(pod.id.clone());
        } else if live_run(state, &pod.id).is_none() && run_due(state, pod) {
            plan.due.push(pod.id.clone());
        }
    }
    plan
}
