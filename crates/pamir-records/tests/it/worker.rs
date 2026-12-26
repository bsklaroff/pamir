//! The worker role's decisions, its plain functions, and its records in a
//! store.

use std::{collections::BTreeSet, error::Error, fmt::Write as _};

use insta::assert_snapshot;
use pamir_database::{Database, Outcome, Records, Settings, Write};
use pamir_records::{
    shared::{
        PodKey,
        schema::{
            Container, DesiredState, Listener, Manager, NamespaceConfig, NetworkMode, PathListener,
            Pod, PodSpec, RestartPolicy, WorkerConfig, WorkloadUser, listener,
        },
    },
    worker::{
        AllDesired, Asked, RunStart, Worker, WorkerChange, WorkerRecord, WorkerState,
        namespace_status, next_run_removal, pod_status, start_plan,
    },
};
use pamir_service_lifecycle::TestThreads;
use prost_types::{Duration, Timestamp};
use tempfile::tempdir_in;

/// The time `seconds` after the epoch.
fn at(seconds: i64) -> Timestamp {
    Timestamp { seconds, nanos: 0 }
}

/// A run's start at `seconds`, with netshim's wire format 1.
fn start_at(seconds: i64) -> RunStart {
    RunStart {
        now: at(seconds),
        netshim_wire_format: 1,
    }
}

/// Decides `change` against `state`, applies what it writes, and gives a line
/// of what came of it.
fn hand(state: &mut WorkerState, change: WorkerChange) -> String {
    match Worker::decide(state, change) {
        Ok((effects, writes)) => {
            for write in &writes {
                Worker::apply(state, write, 0);
            }
            format!("stored {} writes: {effects:?}", writes.len())
        }
        Err(refusal) => format!("refused: {refusal}"),
    }
}

/// The settings that pamird applies at its start, before anything else.
fn settings() -> WorkerChange {
    WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: "2113929216-2130706431".to_owned(),
    }
}

/// The pods and the runs of `state`, a line each.
fn described(state: &WorkerState) -> String {
    let mut lines = String::new();
    for pod in state.pods().values() {
        let _ = writeln!(
            lines,
            "pod {}.{} {} generation {} {:?} spec {}",
            pod.namespace,
            pod.name,
            pod.id,
            pod.generation,
            pod.desired_state(),
            pod.spec_id
        );
    }
    for run in state.runs().values() {
        let containers: Vec<String> = run
            .containers
            .iter()
            .map(|container| {
                format!(
                    "{}:{:?}:{}:{:?}",
                    container.name,
                    container.state(),
                    container.starts,
                    container.exit_status
                )
            })
            .collect();
        let _ = writeln!(
            lines,
            "run {} of {} generation {} {:?} {:?} address {:?} containers {}",
            run.number,
            run.pod_id,
            run.generation,
            run.state(),
            run.end_reason,
            run.address.map(|address| (address.block, address.pair)),
            containers.join(" ")
        );
    }
    for block in state.id_blocks().values() {
        let _ = writeln!(
            lines,
            "id block {} of {}, mapped by {:?}",
            block.number,
            block.namespace,
            state.runs_mapping(block.number).collect::<Vec<_>>()
        );
    }
    lines
}

fn namespace_config(namespace: &str, generation: u64) -> NamespaceConfig {
    NamespaceConfig {
        namespace: namespace.to_owned(),
        id: format!("{namespace}-id"),
        generation,
        ..NamespaceConfig::default()
    }
}

/// A spec of one container, `app`, with `restart`, and a listener where
/// `listens`, so that its runs have a netshim.
fn spec(
    id: &str,
    pod_id: &str,
    restart: RestartPolicy,
    network: NetworkMode,
    listens: bool,
) -> PodSpec {
    PodSpec {
        id: id.to_owned(),
        pod_id: pod_id.to_owned(),
        runtime: "runsc".to_owned(),
        network: network.into(),
        restart: restart.into(),
        containers: vec![Container {
            name: "app".to_owned(),
            image: "sha256:aa".to_owned(),
            ..Container::default()
        }],
        listeners: if listens {
            vec![Listener {
                name: "web".to_owned(),
                form: Some(listener::Form::Path(PathListener {})),
                callers: Vec::new(),
            }]
        } else {
            Vec::new()
        },
        ..PodSpec::default()
    }
}

fn pod(name: &str, id: &str, generation: u64, spec_id: &str, desired: DesiredState) -> Pod {
    Pod {
        namespace: "shop".to_owned(),
        name: name.to_owned(),
        id: id.to_owned(),
        manager: Manager::Tenant.into(),
        generation,
        spec_id: spec_id.to_owned(),
        desired_state: desired.into(),
        created_at: Some(at(0)),
    }
}

/// The node's rule for each statement of what a pod should be, and the facts of
/// its runs: a pod refused for what the worker lacks, which stores nothing, a
/// new pod and its first run stored together, a statement sent twice changing
/// nothing, a stop, a new generation with a new spec replacing the live run, an
/// older statement, and another pod under the name, which is stored, and is due
/// a run once the first is removed. A pod released before its first run is
/// removed as any other, and the last removal under a name makes no pod due a
/// run. A stopped pod sent running again at the generation the worker holds
/// begins a run, as from a copy of the control role's store put back, and a pod
/// sent as being removed is refused, since the control role sends a removal
/// instead.
#[test]
fn follows_the_nodes_rule() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    hand(&mut state, settings());
    let mut seen = String::new();
    let first = pod("web", "id-1", 1, "spec-1", DesiredState::Running);
    let first_spec = spec(
        "spec-1",
        "id-1",
        RestartPolicy::Never,
        NetworkMode::None,
        true,
    );
    for (label, change) in [
        (
            "with no namespace",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: Some(first_spec.clone()),
                start: start_at(1),
            },
        ),
        (
            "the namespace",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        ),
        (
            "the namespace again",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        ),
        (
            "with no spec",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: None,
                start: start_at(1),
            },
        ),
        (
            "with another pod's spec",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: Some(spec(
                    "spec-1",
                    "id-9",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    true,
                )),
                start: start_at(1),
            },
        ),
        (
            "with no desired state",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 1, "spec-1", DesiredState::Unspecified),
                spec: Some(first_spec.clone()),
                start: start_at(1),
            },
        ),
        (
            "a new pod",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: Some(first_spec.clone()),
                start: start_at(1),
            },
        ),
        (
            "the same again",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: Some(first_spec.clone()),
                start: start_at(2),
            },
        ),
        (
            "the same generation, with a spec that the worker lacks",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 1, "spec-other", DesiredState::Running),
                spec: Some(spec(
                    "spec-other",
                    "id-1",
                    RestartPolicy::Always,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(2),
            },
        ),
        (
            "netshim started",
            WorkerChange::ContainerStarted {
                run: 1,
                container: "netshim".to_owned(),
                now: at(3),
            },
        ),
        (
            "app started",
            WorkerChange::ContainerStarted {
                run: 1,
                container: "app".to_owned(),
                now: at(3),
            },
        ),
        ("running", WorkerChange::RunRunning { run: 1, now: at(3) }),
        (
            "a stop",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 1, "spec-1", DesiredState::Stopped),
                spec: None,
                start: start_at(4),
            },
        ),
        (
            "a restart with a new spec, without it",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 2, "spec-2", DesiredState::Running),
                spec: None,
                start: start_at(5),
            },
        ),
        (
            "a restart with a new spec",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 2, "spec-2", DesiredState::Running),
                spec: Some(spec(
                    "spec-2",
                    "id-1",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(5),
            },
        ),
        (
            "the replaced run ended",
            WorkerChange::EndRun {
                run: 1,
                reason: "replaced".to_owned(),
                message: String::new(),
                now: at(6),
            },
        ),
        (
            "the run it is due",
            WorkerChange::BeginRun {
                pod_id: "id-1".to_owned(),
                start: start_at(7),
            },
        ),
        (
            "the run it is due, again",
            WorkerChange::BeginRun {
                pod_id: "id-1".to_owned(),
                start: start_at(7),
            },
        ),
        (
            "an older statement",
            WorkerChange::Desire {
                pod: first.clone(),
                spec: Some(first_spec.clone()),
                start: start_at(8),
            },
        ),
        (
            "another pod under the name",
            WorkerChange::Desire {
                pod: pod("web", "id-2", 1, "spec-3", DesiredState::Running),
                spec: Some(spec(
                    "spec-3",
                    "id-2",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(9),
            },
        ),
        (
            "a run of the other pod, too early",
            WorkerChange::BeginRun {
                pod_id: "id-2".to_owned(),
                start: start_at(9),
            },
        ),
        (
            "the removal, while the run is live",
            WorkerChange::FinishRemoval {
                pod_id: "id-1".to_owned(),
            },
        ),
        (
            "the stopped run ended",
            WorkerChange::EndRun {
                run: 2,
                reason: "stopped".to_owned(),
                message: String::new(),
                now: at(10),
            },
        ),
        (
            "the removal, after which the other pod is due a run",
            WorkerChange::FinishRemoval {
                pod_id: "id-1".to_owned(),
            },
        ),
        (
            "the run the other pod is due",
            WorkerChange::BeginRun {
                pod_id: "id-2".to_owned(),
                start: start_at(11),
            },
        ),
        (
            "the other pod, sent again",
            WorkerChange::Desire {
                pod: pod("web", "id-2", 1, "spec-3", DesiredState::Running),
                spec: None,
                start: start_at(12),
            },
        ),
        (
            "a third pod under the name",
            WorkerChange::Desire {
                pod: pod("web", "id-3", 1, "spec-4", DesiredState::Running),
                spec: Some(spec(
                    "spec-4",
                    "id-3",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(13),
            },
        ),
        (
            "the third pod released before its first run",
            WorkerChange::Release {
                pod_id: "id-3".to_owned(),
            },
        ),
        (
            "the third pod's removal",
            WorkerChange::FinishRemoval {
                pod_id: "id-3".to_owned(),
            },
        ),
        (
            "the other pod's run ended",
            WorkerChange::EndRun {
                run: 3,
                reason: "stopped".to_owned(),
                message: String::new(),
                now: at(14),
            },
        ),
        (
            "the other pod's removal, after which none is due a run",
            WorkerChange::FinishRemoval {
                pod_id: "id-2".to_owned(),
            },
        ),
        (
            "a pod it does not have, released",
            WorkerChange::Release {
                pod_id: "id-9".to_owned(),
            },
        ),
        (
            "a pod that restarts by itself",
            WorkerChange::Desire {
                pod: pod("api", "id-4", 1, "spec-5", DesiredState::Running),
                spec: Some(spec(
                    "spec-5",
                    "id-4",
                    RestartPolicy::Always,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(16),
            },
        ),
        (
            "its stop",
            WorkerChange::Desire {
                pod: pod("api", "id-4", 1, "spec-5", DesiredState::Stopped),
                spec: None,
                start: start_at(17),
            },
        ),
        (
            "its run ended",
            WorkerChange::EndRun {
                run: 4,
                reason: "stopped".to_owned(),
                message: String::new(),
                now: at(18),
            },
        ),
        (
            "running again at the generation the worker holds",
            WorkerChange::Desire {
                pod: pod("api", "id-4", 1, "spec-5", DesiredState::Running),
                spec: None,
                start: start_at(19),
            },
        ),
        (
            "a pod sent as being removed",
            WorkerChange::Desire {
                pod: pod("db", "id-5", 1, "spec-6", DesiredState::Removed),
                spec: Some(spec(
                    "spec-6",
                    "id-5",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(20),
            },
        ),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
    }
    seen.push_str(&described(&state));
    assert_snapshot!(seen, @r#"
    with no namespace: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the worker holds no config of the namespace `shop`" }]
    the namespace: stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
    the namespace again: stored 0 writes: [NamespaceStatusChanged { namespace: "shop" }]
    with no spec: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the worker holds no spec `spec-1`, and none was sent" }]
    with another pod's spec: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the spec `spec-1` is not the spec the pod names" }]
    with no desired state: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the pod `shop.web` has no desired state it may be sent with, or no manager" }]
    a new pod: stored 4 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    the same again: stored 0 writes: [PodChanged { pod_id: "id-1" }]
    the same generation, with a spec that the worker lacks: stored 0 writes: [PodChanged { pod_id: "id-1" }]
    netshim started: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    app started: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    running: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    a stop: stored 1 writes: [StopRun { run: 1, reason: "stopped" }, PodChanged { pod_id: "id-1" }]
    a restart with a new spec, without it: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the worker holds no spec `spec-2`, and none was sent" }]
    a restart with a new spec: stored 2 writes: [StopRun { run: 1, reason: "replaced" }, PodChanged { pod_id: "id-1" }]
    the replaced run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
    the run it is due: stored 2 writes: [StartRun { run: 2 }, PodChanged { pod_id: "id-1" }]
    the run it is due, again: refused: the pod `id-1` is not due a run
    an older statement: stored 0 writes: [PodChanged { pod_id: "id-1" }]
    another pod under the name: stored 3 writes: [PodChanged { pod_id: "id-1" }, StopRun { run: 2, reason: "stopped" }, RemovePod { pod_id: "id-1" }, PodChanged { pod_id: "id-2" }]
    a run of the other pod, too early: refused: the pod `id-2` is not due a run
    the removal, while the run is live: refused: a run of the pod `id-1` is live or holds a pair of addresses
    the stopped run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    the removal, after which the other pod is due a run: stored 5 writes: [RunRemoved { namespace: "shop", pod: "web", run: 1 }, RunRemoved { namespace: "shop", pod: "web", run: 2 }, PodGone { pod_id: "id-1" }, RunDue { pod_id: "id-2" }]
    the run the other pod is due: stored 2 writes: [StartRun { run: 3 }, PodChanged { pod_id: "id-2" }]
    the other pod, sent again: stored 0 writes: [PodChanged { pod_id: "id-2" }]
    a third pod under the name: stored 3 writes: [PodChanged { pod_id: "id-2" }, StopRun { run: 3, reason: "stopped" }, RemovePod { pod_id: "id-2" }, PodChanged { pod_id: "id-3" }]
    the third pod released before its first run: stored 1 writes: [PodChanged { pod_id: "id-3" }, RemovePod { pod_id: "id-3" }]
    the third pod's removal: stored 2 writes: [PodGone { pod_id: "id-3" }]
    the other pod's run ended: stored 1 writes: [PodChanged { pod_id: "id-2" }]
    the other pod's removal, after which none is due a run: stored 3 writes: [RunRemoved { namespace: "shop", pod: "web", run: 3 }, PodGone { pod_id: "id-2" }]
    a pod it does not have, released: stored 0 writes: [PodGone { pod_id: "id-9" }]
    a pod that restarts by itself: stored 4 writes: [StartRun { run: 4 }, PodChanged { pod_id: "id-4" }]
    its stop: stored 1 writes: [StopRun { run: 4, reason: "stopped" }, PodChanged { pod_id: "id-4" }]
    its run ended: stored 1 writes: [PodChanged { pod_id: "id-4" }]
    running again at the generation the worker holds: stored 3 writes: [StartRun { run: 5 }, PodChanged { pod_id: "id-4" }]
    a pod sent as being removed: stored 0 writes: [PodRefused { pod_id: "id-5", message: "the pod `shop.db` has no desired state it may be sent with, or no manager" }]
    pod shop.api id-4 generation 1 Running spec spec-5
    run 4 of id-4 generation 1 Ended "stopped" address None containers app:Created:0:None
    run 5 of id-4 generation 1 Starting "" address None containers app:Created:0:None
    id block 32256 of shop, mapped by [5]
    "#);
    Ok(())
}

/// The list the control role sends at a full sync, as one change: the configs
/// it names held, and each pod it names asked for against the state the ones
/// before leave, so that two new pods take two runs and two pairs of addresses.
/// A pod refused for want of its spec does not refuse the rest. Two pods of one
/// name that the list does not name are released, and a namespace's config that
/// it does not name is dropped.
#[test]
fn takes_the_list_as_one_change() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    hand(&mut state, settings());
    let mut seen = String::new();
    for change in [
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        WorkerChange::HoldNamespaceConfig(namespace_config("gone", 1)),
        WorkerChange::Desire {
            pod: pod("stale", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::Desire {
            pod: pod("stale", "id-2", 1, "spec-2", DesiredState::Running),
            spec: Some(spec(
                "spec-2",
                "id-2",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
    ] {
        writeln!(seen, "{}", hand(&mut state, change))?;
    }
    let all_desired = AllDesired {
        worker_config: Some(WorkerConfig {
            generation: 1,
            ..WorkerConfig::default()
        }),
        namespace_configs: vec![namespace_config("shop", 1)],
        pods: vec![
            Asked {
                pod: pod("api", "id-3", 1, "spec-3", DesiredState::Running),
                spec: Some(spec(
                    "spec-3",
                    "id-3",
                    RestartPolicy::Always,
                    NetworkMode::Internet,
                    false,
                )),
            },
            Asked {
                pod: pod("job", "id-4", 1, "spec-4", DesiredState::Running),
                spec: Some(spec(
                    "spec-4",
                    "id-4",
                    RestartPolicy::Never,
                    NetworkMode::Internet,
                    false,
                )),
            },
            Asked {
                pod: pod("bare", "id-5", 1, "spec-5", DesiredState::Running),
                spec: None,
            },
        ],
        start: start_at(2),
    };
    writeln!(
        seen,
        "the list: {}",
        hand(&mut state, WorkerChange::TakeAllDesired(all_desired))
    )?;
    seen.push_str(&described(&state));
    let namespaces: Vec<&String> = state.namespace_configs().keys().collect();
    writeln!(seen, "namespaces: {namespaces:?}")?;
    assert_snapshot!(seen, @r#"
    stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
    stored 2 writes: [NamespaceConfigChanged { namespace: "gone" }]
    stored 4 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    stored 3 writes: [PodChanged { pod_id: "id-1" }, StopRun { run: 1, reason: "stopped" }, RemovePod { pod_id: "id-1" }, PodChanged { pod_id: "id-2" }]
    the list: stored 14 writes: [NamespaceConfigDropped { namespace: "gone" }, WorkerConfigChanged, NamespaceStatusChanged { namespace: "shop" }, StartRun { run: 2 }, PodChanged { pod_id: "id-3" }, StartRun { run: 3 }, PodChanged { pod_id: "id-4" }, PodRefused { pod_id: "id-5", message: "the worker holds no spec `spec-5`, and none was sent" }, StopRun { run: 1, reason: "stopped" }, RemovePod { pod_id: "id-1" }, PodChanged { pod_id: "id-2" }, RemovePod { pod_id: "id-2" }]
    pod shop.stale id-1 generation 1 Removed spec spec-1
    pod shop.stale id-2 generation 1 Removed spec spec-2
    pod shop.api id-3 generation 1 Running spec spec-3
    pod shop.job id-4 generation 1 Running spec spec-4
    run 1 of id-1 generation 1 Starting "" address None containers app:Created:0:None
    run 2 of id-3 generation 1 Starting "" address Some((1, 0)) containers app:Created:0:None
    run 3 of id-4 generation 1 Starting "" address Some((1, 1)) containers app:Created:0:None
    id block 32256 of shop, mapped by [1, 2, 3]
    namespaces: ["shop"]
    "#);
    Ok(())
}

/// The worker gives each namespace whose config it holds the lowest block of
/// host ids in its range that no namespace holds, and a run maps it. A
/// namespace keeps its block while a live run maps it, also once its config
/// is dropped, and its config held again finds the same block. So a namespace
/// made while another's run stops takes another block. Where the range has
/// no block free, a namespace holds none, and its status says so, until a
/// block is given up, which goes to it at once. A range that shrinks leaves a
/// namespace whose block it no longer holds with none, and one that grows
/// gives it a block again. A block's number is its place among the host's
/// ids, so a range that begins later leaves a block they share with its
/// namespace. A full sync's list drops the namespaces it does
/// not name first, so a pod of a namespace it holds anew runs in the block
/// the drop frees.
#[test]
fn gives_each_namespace_a_block_of_host_ids() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    let mut seen = String::new();
    let settings = |id_range: &str| WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: id_range.to_owned(),
    };
    let dropped = |namespace: &str| WorkerChange::DropNamespaceConfig {
        namespace: namespace.to_owned(),
    };
    for (label, change) in [
        ("a range of two blocks", settings("2113929216-2114060287")),
        (
            "shop",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        ),
        (
            "a pod of shop",
            WorkerChange::Desire {
                pod: pod("web", "id-1", 1, "spec-1", DesiredState::Running),
                spec: Some(spec(
                    "spec-1",
                    "id-1",
                    RestartPolicy::Never,
                    NetworkMode::None,
                    false,
                )),
                start: start_at(1),
            },
        ),
        ("shop dropped while its run stops", dropped("shop")),
        (
            "shop again",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 2)),
        ),
        ("shop dropped again", dropped("shop")),
        (
            "fresh",
            WorkerChange::HoldNamespaceConfig(namespace_config("fresh", 1)),
        ),
        (
            "cache, with no block free",
            WorkerChange::HoldNamespaceConfig(namespace_config("cache", 1)),
        ),
        (
            "shop's run ended",
            WorkerChange::EndRun {
                run: 1,
                reason: "stopped".to_owned(),
                message: String::new(),
                now: at(2),
            },
        ),
        ("fresh dropped", dropped("fresh")),
        (
            "edge",
            WorkerChange::HoldNamespaceConfig(namespace_config("edge", 1)),
        ),
        ("a range of one block", settings("2113929216-2113994751")),
        (
            "a range of two blocks again",
            settings("2113929216-2114060287"),
        ),
        (
            "a range that begins a block later",
            settings("2113994752-2114125823"),
        ),
        (
            "a full sync's list that drops edge for late, with a pod of late",
            WorkerChange::TakeAllDesired(AllDesired {
                worker_config: None,
                namespace_configs: vec![namespace_config("cache", 1), namespace_config("late", 1)],
                pods: vec![Asked {
                    pod: Pod {
                        namespace: "late".to_owned(),
                        ..pod("job", "id-9", 1, "spec-9", DesiredState::Running)
                    },
                    spec: Some(spec(
                        "spec-9",
                        "id-9",
                        RestartPolicy::Never,
                        NetworkMode::None,
                        false,
                    )),
                }],
                start: start_at(5),
            }),
        ),
    ] {
        let line = hand(&mut state, change);
        let blocks: Vec<String> = state
            .id_blocks()
            .values()
            .map(|block| format!("{} {}", block.number, block.namespace))
            .collect();
        writeln!(seen, "{label}: {line}; blocks {blocks:?}")?;
        if label == "cache, with no block free" {
            writeln!(seen, "  {:?}", namespace_status(&state, "cache"))?;
        }
    }
    let run = state.run(1);
    writeln!(seen, "run 1 maps {:?}", run.and_then(|run| run.id_block))?;
    let late = state.latest_run("id-9");
    writeln!(
        seen,
        "late's run: {:?}",
        late.map(|run| (run.state(), &run.end_reason, run.id_block))
    )?;
    assert_snapshot!(seen, @r#"
    a range of two blocks: stored 1 writes: []; blocks []
    shop: stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]; blocks ["32256 shop"]
    a pod of shop: stored 4 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]; blocks ["32256 shop"]
    shop dropped while its run stops: stored 1 writes: [NamespaceConfigDropped { namespace: "shop" }]; blocks ["32256 shop"]
    shop again: stored 1 writes: [NamespaceConfigChanged { namespace: "shop" }]; blocks ["32256 shop"]
    shop dropped again: stored 1 writes: [NamespaceConfigDropped { namespace: "shop" }]; blocks ["32256 shop"]
    fresh: stored 2 writes: [NamespaceConfigChanged { namespace: "fresh" }]; blocks ["32256 shop", "32257 fresh"]
    cache, with no block free: stored 1 writes: [NamespaceConfigChanged { namespace: "cache" }]; blocks ["32256 shop", "32257 fresh"]
      Some(NamespaceStatus { namespace: "cache", namespace_id: "cache-id", generation: 1, problems: ["this worker's range of host ids, 2113929216-2114060287, has no block free for the namespace"], id_block: None })
    shop's run ended: stored 3 writes: [PodChanged { pod_id: "id-1" }, NamespaceStatusChanged { namespace: "cache" }]; blocks ["32256 cache", "32257 fresh"]
    fresh dropped: stored 2 writes: [NamespaceConfigDropped { namespace: "fresh" }]; blocks ["32256 cache"]
    edge: stored 2 writes: [NamespaceConfigChanged { namespace: "edge" }]; blocks ["32256 cache", "32257 edge"]
    a range of one block: stored 2 writes: [NamespaceStatusChanged { namespace: "edge" }]; blocks ["32256 cache"]
    a range of two blocks again: stored 2 writes: [NamespaceStatusChanged { namespace: "edge" }]; blocks ["32256 cache", "32257 edge"]
    a range that begins a block later: stored 3 writes: [NamespaceStatusChanged { namespace: "cache" }]; blocks ["32257 edge", "32258 cache"]
    a full sync's list that drops edge for late, with a pod of late: stored 9 writes: [NamespaceConfigDropped { namespace: "edge" }, NamespaceStatusChanged { namespace: "cache" }, NamespaceConfigChanged { namespace: "late" }, StartRun { run: 2 }, PodChanged { pod_id: "id-9" }, PodChanged { pod_id: "id-1" }, RemovePod { pod_id: "id-1" }]; blocks ["32257 late", "32258 cache"]
    run 1 maps Some(32256)
    late's run: Some((Starting, "", Some(32257)))
    "#);
    Ok(())
}

/// A pod that restarts by itself is due a run whenever its run ends, and one
/// that does not is due one only for a generation that has none. An
/// `internet` pod's runs take pairs of addresses, and a block that empties
/// is given up once its pairs are freed.
#[test]
fn restarts_runs_and_gives_out_addresses() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    hand(&mut state, settings());
    let mut seen = String::new();
    for (label, change) in [
        (
            "the namespace",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        ),
        (
            "an internet pod that restarts",
            WorkerChange::Desire {
                pod: pod("api", "id-1", 1, "spec-1", DesiredState::Running),
                spec: Some(spec(
                    "spec-1",
                    "id-1",
                    RestartPolicy::Always,
                    NetworkMode::Internet,
                    false,
                )),
                start: start_at(1),
            },
        ),
        (
            "an internet pod that does not",
            WorkerChange::Desire {
                pod: pod("job", "id-2", 1, "spec-2", DesiredState::Running),
                spec: Some(spec(
                    "spec-2",
                    "id-2",
                    RestartPolicy::Never,
                    NetworkMode::Internet,
                    false,
                )),
                start: start_at(1),
            },
        ),
        (
            "the first app exited",
            WorkerChange::ContainerExited {
                run: 1,
                container: "app".to_owned(),
                exit_status: 1,
                out_of_memory: false,
                now: at(2),
            },
        ),
        (
            "the first run ended",
            WorkerChange::EndRun {
                run: 1,
                reason: "exited".to_owned(),
                message: String::new(),
                now: at(2),
            },
        ),
        (
            "the second run ended",
            WorkerChange::EndRun {
                run: 2,
                reason: "out-of-memory".to_owned(),
                message: String::new(),
                now: at(2),
            },
        ),
        (
            "the second pod's next run",
            WorkerChange::BeginRun {
                pod_id: "id-2".to_owned(),
                start: start_at(3),
            },
        ),
        (
            "the first pod's next run",
            WorkerChange::BeginRun {
                pod_id: "id-1".to_owned(),
                start: start_at(3),
            },
        ),
        (
            "the first run's pair freed",
            WorkerChange::FreeAddress { run: 1 },
        ),
        (
            "the second run's pair freed",
            WorkerChange::FreeAddress { run: 2 },
        ),
        (
            "the live run's pair freed",
            WorkerChange::FreeAddress { run: 3 },
        ),
        (
            "the third run ended",
            WorkerChange::EndRun {
                run: 3,
                reason: "stopped".to_owned(),
                message: String::new(),
                now: at(4),
            },
        ),
        (
            "the third run's pair freed",
            WorkerChange::FreeAddress { run: 3 },
        ),
        ("the block given up", WorkerChange::GiveUpBlock { block: 1 }),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
    }
    seen.push_str(&described(&state));
    let blocks: Vec<_> = state.address_blocks().values().collect();
    writeln!(seen, "blocks: {blocks:?}")?;
    let machine = state.machine();
    writeln!(
        seen,
        "next run {}, blocks taken {}, last block {:?}",
        machine.next_run_number, machine.address_blocks_taken, machine.last_address_block
    )?;
    assert_snapshot!(seen, @r#"
    the namespace: stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
    an internet pod that restarts: stored 5 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    an internet pod that does not: stored 5 writes: [StartRun { run: 2 }, PodChanged { pod_id: "id-2" }]
    the first app exited: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    the first run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
    the second run ended: stored 1 writes: [PodChanged { pod_id: "id-2" }]
    the second pod's next run: refused: the pod `id-2` is not due a run
    the first pod's next run: stored 3 writes: [StartRun { run: 3 }, PodChanged { pod_id: "id-1" }]
    the first run's pair freed: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    the second run's pair freed: stored 1 writes: [PodChanged { pod_id: "id-2" }]
    the live run's pair freed: refused: run 3 has not ended
    the third run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
    the third run's pair freed: stored 2 writes: [PodChanged { pod_id: "id-1" }, BlockEmptied { block: 1 }]
    the block given up: stored 1 writes: []
    pod shop.api id-1 generation 1 Running spec spec-1
    pod shop.job id-2 generation 1 Running spec spec-2
    run 1 of id-1 generation 1 Ended "exited" address None containers app:Exited:0:Some(1)
    run 2 of id-2 generation 1 Ended "out-of-memory" address None containers app:Created:0:None
    run 3 of id-1 generation 1 Ended "stopped" address None containers app:Created:0:None
    id block 32256 of shop, mapped by []
    blocks: []
    next run 4, blocks taken 1, last block Some(1)
    "#);
    Ok(())
}

/// The machine's record: the host's forwarding recorded once, the settings
/// applied, and a change of a setting refused while a live run depends on it.
/// A run of a pod that runs as the host's users maps no ids, so the range of
/// host ids may change under it. An ended run that still holds its pair, as
/// each does at pamird's start after a reboot, does not keep the address
/// range from changing, and the change frees its pair and its block.
#[test]
fn keeps_the_machine() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    let mut seen = String::new();
    let settings = |address_range: &str, id_range: &str| WorkerChange::ApplySettings {
        address_range: address_range.to_owned(),
        uplinks: "default".to_owned(),
        id_range: id_range.to_owned(),
    };
    for (label, change) in [
        (
            "forwarding off",
            WorkerChange::RecordForwarding { was_off: true },
        ),
        (
            "forwarding on",
            WorkerChange::RecordForwarding { was_off: false },
        ),
        (
            "settings",
            settings("10.250.0.0/16", "2113929216-2130706431"),
        ),
        (
            "the same settings",
            settings("10.250.0.0/16", "2113929216-2130706431"),
        ),
        (
            "the namespace",
            WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        ),
        (
            "an internet pod",
            WorkerChange::Desire {
                pod: pod("api", "id-1", 1, "spec-1", DesiredState::Running),
                spec: Some(spec(
                    "spec-1",
                    "id-1",
                    RestartPolicy::Never,
                    NetworkMode::Internet,
                    false,
                )),
                start: start_at(1),
            },
        ),
        (
            "another address range",
            settings("10.251.0.0/16", "2113929216-2130706431"),
        ),
        (
            "another id range",
            settings("10.250.0.0/16", "2147483648-2164260863"),
        ),
        (
            "the run ended",
            WorkerChange::EndRun {
                run: 1,
                reason: "exited".to_owned(),
                message: String::new(),
                now: at(2),
            },
        ),
        (
            "a pod that runs as the host's users",
            WorkerChange::Desire {
                pod: pod("mountd", "id-2", 1, "spec-2", DesiredState::Running),
                spec: Some(PodSpec {
                    host_users: true,
                    ..spec(
                        "spec-2",
                        "id-2",
                        RestartPolicy::Never,
                        NetworkMode::None,
                        false,
                    )
                }),
                start: start_at(3),
            },
        ),
        (
            "another id range, with a live run that maps no ids",
            settings("10.250.0.0/16", "2147483648-2164260863"),
        ),
        (
            "another address range, with a pair an ended run holds",
            settings("10.251.0.0/16", "2147483648-2164260863"),
        ),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
        writeln!(
            seen,
            "  run 1 holds {:?}, blocks of addresses {:?}",
            state
                .run(1)
                .and_then(|run| run.address)
                .map(|address| (address.block, address.pair)),
            state.address_blocks().keys().collect::<Vec<_>>()
        )?;
    }
    writeln!(seen, "{:?}", state.machine())?;
    assert_snapshot!(seen, @r#"
    forwarding off: stored 1 writes: []
      run 1 holds None, blocks of addresses []
    forwarding on: stored 0 writes: []
      run 1 holds None, blocks of addresses []
    settings: stored 1 writes: []
      run 1 holds None, blocks of addresses []
    the same settings: stored 0 writes: []
      run 1 holds None, blocks of addresses []
    the namespace: stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
      run 1 holds None, blocks of addresses []
    an internet pod: stored 5 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
      run 1 holds Some((1, 0)), blocks of addresses [1]
    another address range: refused: the address range cannot change from `10.250.0.0/16` while a run depends on it
      run 1 holds Some((1, 0)), blocks of addresses [1]
    another id range: refused: the range of host ids cannot change from `2113929216-2130706431` while a run depends on it
      run 1 holds Some((1, 0)), blocks of addresses [1]
    the run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      run 1 holds Some((1, 0)), blocks of addresses [1]
    a pod that runs as the host's users: stored 4 writes: [StartRun { run: 2 }, PodChanged { pod_id: "id-2" }]
      run 1 holds Some((1, 0)), blocks of addresses [1]
    another id range, with a live run that maps no ids: stored 3 writes: [NamespaceStatusChanged { namespace: "shop" }]
      run 1 holds Some((1, 0)), blocks of addresses [1]
    another address range, with a pair an ended run holds: stored 3 writes: [PodChanged { pod_id: "id-1" }]
      run 1 holds None, blocks of addresses []
    Machine { next_run_number: 3, next_project_id: 0, address_blocks_taken: 1, last_address_block: Some(1), forwarding_was_off: Some(true), applied_address_range: "10.251.0.0/16", applied_uplinks: "default", applied_id_range: "2147483648-2164260863" }
    "#);
    Ok(())
}

/// The statuses a worker sends: a pod's, from its records and the pod runner's
/// wait, with a container that was running when its run ended as exited, and a
/// namespace's, with its block of host ids and the problems its records show
/// against the worker's range of host ids, which holds two blocks, so the third
/// namespace finds none free, and its workload user has the range's first uid
/// and its last gid. A worker that has applied no range says so. A run of a pod
/// of a namespace with a problem is stored as ended for want of ids, and a pod
/// that restarts by itself is due another. A pod that runs as the host's users
/// maps no ids, and its run starts.
#[test]
fn says_how_things_are() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    // The limit falls inside the last character that fits.
    let long = format!("the relay said {}", "é".repeat(3000));
    let mut seen = String::new();
    let mut unset = WorkerState::default();
    hand(
        &mut unset,
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
    );
    writeln!(
        seen,
        "before any settings: {:?}",
        namespace_status(&unset, "shop")
    )?;
    for change in [
        WorkerChange::ApplySettings {
            address_range: "10.250.0.0/16".to_owned(),
            uplinks: "default".to_owned(),
            id_range: "2113929216-2114060287".to_owned(),
        },
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 3)),
        WorkerChange::HoldNamespaceConfig(namespace_config("cache", 1)),
        WorkerChange::HoldNamespaceConfig(NamespaceConfig {
            namespace: "edge".to_owned(),
            id: "edge-id".to_owned(),
            generation: 1,
            workload_user: Some(WorkloadUser {
                uid: Some(1000),
                gid: Some(1000),
                host_uid: 2_113_929_216,
                host_gid: 2_114_060_287,
            }),
            ..NamespaceConfig::default()
        }),
        WorkerChange::Desire {
            pod: pod("web", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Always,
                NetworkMode::None,
                true,
            )),
            start: start_at(1),
        },
        WorkerChange::ContainerStarted {
            run: 1,
            container: "app".to_owned(),
            now: at(1),
        },
        WorkerChange::ContainerExited {
            run: 1,
            container: "app".to_owned(),
            exit_status: 137,
            out_of_memory: true,
            now: at(1),
        },
        WorkerChange::ContainerStarted {
            run: 1,
            container: "app".to_owned(),
            now: at(2),
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: long.clone(),
            now: at(2),
        },
        WorkerChange::Desire {
            pod: Pod {
                namespace: "edge".to_owned(),
                ..pod("gate", "id-2", 1, "spec-2", DesiredState::Running)
            },
            spec: Some(spec(
                "spec-2",
                "id-2",
                RestartPolicy::Always,
                NetworkMode::None,
                false,
            )),
            start: start_at(3),
        },
        WorkerChange::Desire {
            pod: Pod {
                namespace: "edge".to_owned(),
                ..pod("mountd", "id-3", 1, "spec-3", DesiredState::Running)
            },
            spec: Some(PodSpec {
                host_users: true,
                ..spec(
                    "spec-3",
                    "id-3",
                    RestartPolicy::Always,
                    NetworkMode::None,
                    false,
                )
            }),
            start: start_at(3),
        },
    ] {
        writeln!(seen, "{}", hand(&mut state, change))?;
    }
    let message = state
        .run(1)
        .map(|run| run.end_message.as_str())
        .unwrap_or_default();
    writeln!(
        seen,
        "an end message of {} bytes, kept as its first {}: {}",
        long.len(),
        message.len(),
        long.starts_with(message)
    )?;
    let edge = state.latest_run("id-2");
    writeln!(
        seen,
        "{:?}",
        edge.map(|run| (run.state(), &run.end_reason, &run.end_message))
    )?;
    writeln!(
        seen,
        "{:?}",
        pod_status(
            &state,
            "id-1",
            Some(at(5)),
            Some("the relay gave up".to_owned())
        )
        .map(|mut status| {
            if let Some(run) = &mut status.run {
                run.end_message.truncate(14);
            }
            status
        })
    )?;
    writeln!(seen, "{:?}", pod_status(&state, "id-9", None, None))?;
    writeln!(seen, "{:?}", namespace_status(&state, "shop"))?;
    writeln!(seen, "{:?}", namespace_status(&state, "edge"))?;
    assert_snapshot!(seen, @r#"
    before any settings: Some(NamespaceStatus { namespace: "shop", namespace_id: "shop-id", generation: 1, problems: ["this worker has applied no range of host ids"], id_block: None })
    stored 1 writes: []
    stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
    stored 2 writes: [NamespaceConfigChanged { namespace: "cache" }]
    stored 1 writes: [NamespaceConfigChanged { namespace: "edge" }]
    stored 4 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
    stored 4 writes: [RunDue { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }]
    stored 4 writes: [StartRun { run: 3 }, PodChanged { pod_id: "id-3" }]
    an end message of 6015 bytes, kept as its first 4095: true
    Some((Ended, "no-ids", "this worker's range of host ids, 2113929216-2114060287, has no block free for the namespace; the workload user's host uid, 2113929216, is inside this worker's range of host ids, 2113929216-2114060287; the workload user's host gid, 2114060287, is inside this worker's range of host ids, 2113929216-2114060287"))
    Some(PodStatus { pod_id: "id-1", generation: 1, desired_state: Running, spec_id: "spec-1", run: Some(PodRun { number: 1, pod_id: "id-1", generation: 1, spec_id: "spec-1", state: Ended, began_at: Some(Timestamp { seconds: 1, nanos: 0 }), running_at: None, ended_at: Some(Timestamp { seconds: 2, nanos: 0 }), end_reason: "exited", end_message: "the relay said", netshim_wire_format: Some(1), address: None, containers: [PodRunContainer { name: "netshim", state: Created, starts: 0, started_at: None, exited_at: None, exit_status: None, out_of_memory: false, project_id: None }, PodRunContainer { name: "app", state: Exited, starts: 2, started_at: Some(Timestamp { seconds: 2, nanos: 0 }), exited_at: Some(Timestamp { seconds: 2, nanos: 0 }), exit_status: None, out_of_memory: false, project_id: None }], id_block: Some(32256) }), relay_failure: "the relay gave up", waiting_until: Some(Timestamp { seconds: 5, nanos: 0 }) })
    None
    Some(NamespaceStatus { namespace: "shop", namespace_id: "shop-id", generation: 3, problems: [], id_block: Some(32256) })
    Some(NamespaceStatus { namespace: "edge", namespace_id: "edge-id", generation: 1, problems: ["this worker's range of host ids, 2113929216-2114060287, has no block free for the namespace", "the workload user's host uid, 2113929216, is inside this worker's range of host ids, 2113929216-2114060287", "the workload user's host gid, 2114060287, is inside this worker's range of host ids, 2113929216-2114060287"], id_block: None })
    "#);
    Ok(())
}

/// An ended run that is not its pod's latest is kept for its namespace's
/// time, and then removed with a spec that nothing else names. A pod's latest
/// run is kept whatever its time, and so is a run that still holds its pair
/// of addresses, until the pair is freed. A spec that a new generation sent
/// and a newer one replaced before any run ran it goes with the newer one.
#[test]
fn keeps_runs_for_their_time() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    hand(&mut state, settings());
    let mut seen = String::new();
    let mut config = namespace_config("shop", 1);
    config.ended_run_retention = Some(Duration {
        seconds: 60,
        nanos: 0,
    });
    for change in [
        WorkerChange::HoldNamespaceConfig(config),
        WorkerChange::Desire {
            pod: pod("job", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(10),
        },
    ] {
        writeln!(seen, "{}", hand(&mut state, change))?;
    }
    writeln!(
        seen,
        "next removal, one run: {:?}",
        next_run_removal(&state)
    )?;
    writeln!(
        seen,
        "the latest run: {}",
        hand(&mut state, WorkerChange::RemoveRun { run: 1 })
    )?;
    for change in [
        WorkerChange::Desire {
            pod: pod("job", "id-1", 2, "spec-2", DesiredState::Running),
            spec: Some(spec(
                "spec-2",
                "id-1",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(20),
        },
        WorkerChange::EndRun {
            run: 2,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(30),
        },
    ] {
        writeln!(seen, "{}", hand(&mut state, change))?;
    }
    writeln!(
        seen,
        "next removal, two runs: {:?}",
        next_run_removal(&state)
    )?;
    writeln!(
        seen,
        "the older run: {}",
        hand(&mut state, WorkerChange::RemoveRun { run: 1 })
    )?;
    writeln!(seen, "next removal after: {:?}", next_run_removal(&state))?;
    let specs: Vec<&str> = state
        .specs_of("id-1")
        .map(|spec| spec.id.as_str())
        .collect();
    writeln!(seen, "specs kept: {specs:?}")?;
    let internet = |generation, spec_id: &str| WorkerChange::Desire {
        pod: pod("api", "id-2", generation, spec_id, DesiredState::Running),
        spec: Some(spec(
            spec_id,
            "id-2",
            RestartPolicy::Always,
            NetworkMode::Internet,
            false,
        )),
        start: start_at(40),
    };
    for (label, change) in [
        ("an internet pod", internet(1, "spec-a")),
        ("a new spec while its run is live", internet(2, "spec-b")),
        ("another before the run ends", internet(3, "spec-c")),
        (
            "the run ended",
            WorkerChange::EndRun {
                run: 3,
                reason: "replaced".to_owned(),
                message: String::new(),
                now: at(50),
            },
        ),
        (
            "the next run",
            WorkerChange::BeginRun {
                pod_id: "id-2".to_owned(),
                start: start_at(51),
            },
        ),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
    }
    let specs: Vec<&str> = state
        .specs_of("id-2")
        .map(|spec| spec.id.as_str())
        .collect();
    writeln!(seen, "specs kept: {specs:?}")?;
    writeln!(
        seen,
        "next removal, while run 3 holds its pair: {:?}",
        next_run_removal(&state)
    )?;
    writeln!(
        seen,
        "run 3: {}",
        hand(&mut state, WorkerChange::RemoveRun { run: 3 })
    )?;
    writeln!(
        seen,
        "its pair freed: {}",
        hand(&mut state, WorkerChange::FreeAddress { run: 3 })
    )?;
    writeln!(seen, "next removal: {:?}", next_run_removal(&state))?;
    assert_snapshot!(seen, @r#"
    stored 2 writes: [NamespaceConfigChanged { namespace: "shop" }]
    stored 4 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }]
    next removal, one run: None
    the latest run: refused: run 1 is its pod's latest run
    stored 4 writes: [StartRun { run: 2 }, PodChanged { pod_id: "id-1" }]
    stored 1 writes: [PodChanged { pod_id: "id-1" }]
    next removal, two runs: Some((1, Timestamp { seconds: 70, nanos: 0 }))
    the older run: stored 2 writes: [RunRemoved { namespace: "shop", pod: "job", run: 1 }]
    next removal after: None
    specs kept: ["spec-2"]
    an internet pod: stored 5 writes: [StartRun { run: 3 }, PodChanged { pod_id: "id-2" }]
    a new spec while its run is live: stored 2 writes: [StopRun { run: 3, reason: "replaced" }, PodChanged { pod_id: "id-2" }]
    another before the run ends: stored 3 writes: [StopRun { run: 3, reason: "replaced" }, PodChanged { pod_id: "id-2" }]
    the run ended: stored 1 writes: [PodChanged { pod_id: "id-2" }, RunDue { pod_id: "id-2" }]
    the next run: stored 3 writes: [StartRun { run: 4 }, PodChanged { pod_id: "id-2" }]
    specs kept: ["spec-a", "spec-c"]
    next removal, while run 3 holds its pair: None
    run 3: refused: run 3 still holds a pair of addresses
    its pair freed: stored 1 writes: [PodChanged { pod_id: "id-2" }]
    next removal: Some((3, Timestamp { seconds: 110, nanos: 0 }))
    "#);
    Ok(())
}

/// The worker keeps what its records still need, and refuses what the pod
/// runner or the control role asks for too early or too late. An older
/// statement that asks for a stop is not taken, nor a pod that is being
/// removed, nor a spec that the pod does not name. A removal is not finished
/// for a pod that is not being removed, or while an ended run holds a pair of
/// addresses, and a block of addresses in use is not given up. A run's removal
/// keeps the spec that the pod names now, and one that another run ran.
#[test]
fn keeps_what_its_records_need() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    let mut seen = String::new();
    hand(
        &mut state,
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
    );
    hand(
        &mut state,
        WorkerChange::ApplySettings {
            address_range: "10.250.0.0/16".to_owned(),
            uplinks: "default".to_owned(),
            id_range: "2113929216-2130706431".to_owned(),
        },
    );
    let asked = |generation, spec_id: &str, sent: &str, desired| WorkerChange::Desire {
        pod: pod("web", "id-1", generation, spec_id, desired),
        spec: Some(spec(
            sent,
            "id-1",
            RestartPolicy::Never,
            NetworkMode::Internet,
            false,
        )),
        start: start_at(1),
    };
    let ended = |run| WorkerChange::EndRun {
        run,
        reason: "replaced".to_owned(),
        message: String::new(),
        now: at(2),
    };
    let begun = || WorkerChange::BeginRun {
        pod_id: "id-1".to_owned(),
        start: start_at(3),
    };
    let finished = || WorkerChange::FinishRemoval {
        pod_id: "id-1".to_owned(),
    };
    for (label, change) in [
        (
            "a spec that the pod does not name",
            asked(1, "spec-1", "spec-2", DesiredState::Running),
        ),
        ("a pod", asked(1, "spec-1", "spec-1", DesiredState::Running)),
        (
            "a restart as it is",
            asked(2, "spec-1", "spec-1", DesiredState::Running),
        ),
        ("its first run ended", ended(1)),
        ("its second", begun()),
        (
            "an older statement, which asks for a stop",
            asked(1, "spec-1", "spec-1", DesiredState::Stopped),
        ),
        (
            "a restart with a new spec",
            asked(3, "spec-2", "spec-2", DesiredState::Running),
        ),
        ("its second run ended", ended(2)),
        ("its third", begun()),
        (
            "the first run's address freed",
            WorkerChange::FreeAddress { run: 1 },
        ),
        (
            "the first run removed, whose spec the second ran",
            WorkerChange::RemoveRun { run: 1 },
        ),
        (
            "a restart with the first spec",
            asked(4, "spec-1", "spec-1", DesiredState::Running),
        ),
        (
            "the second run's address freed",
            WorkerChange::FreeAddress { run: 2 },
        ),
        (
            "the second run removed, whose spec the pod names",
            WorkerChange::RemoveRun { run: 2 },
        ),
        (
            "the block of its addresses given up",
            WorkerChange::GiveUpBlock { block: 1 },
        ),
        ("a removal that no one asked for", finished()),
        (
            "its release",
            WorkerChange::Release {
                pod_id: "id-1".to_owned(),
            },
        ),
        (
            "a restart while it is removed",
            asked(5, "spec-1", "spec-1", DesiredState::Running),
        ),
        (
            "its third run ended, for a reason that is no word",
            WorkerChange::EndRun {
                run: 3,
                reason: "x".repeat(5000),
                message: "y".repeat(5000),
                now: at(2),
            },
        ),
        ("its removal, while that run holds an address", finished()),
        ("that address freed", WorkerChange::FreeAddress { run: 3 }),
        ("its removal", finished()),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
        let mut specs: Vec<&str> = state
            .specs_of("id-1")
            .map(|spec| spec.id.as_str())
            .collect();
        specs.sort_unstable();
        writeln!(
            seen,
            "  pod {:?}, specs {specs:?}, blocks {:?}, reasons and messages {:?}",
            state
                .pod("id-1")
                .map(|pod| (pod.generation, pod.desired_state())),
            state.address_blocks().keys().collect::<Vec<_>>(),
            state
                .runs()
                .values()
                .map(|run| (run.end_reason.len(), run.end_message.len()))
                .collect::<Vec<_>>()
        )?;
    }
    assert_snapshot!(seen, @r#"
    a spec that the pod does not name: stored 0 writes: [PodRefused { pod_id: "id-1", message: "the spec `spec-2` is not the spec the pod names" }]
      pod None, specs [], blocks [], reasons and messages []
    a pod: stored 5 writes: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
      pod Some((1, Running)), specs ["spec-1"], blocks [1], reasons and messages [(0, 0)]
    a restart as it is: stored 1 writes: [StopRun { run: 1, reason: "replaced" }, PodChanged { pod_id: "id-1" }]
      pod Some((2, Running)), specs ["spec-1"], blocks [1], reasons and messages [(0, 0)]
    its first run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
      pod Some((2, Running)), specs ["spec-1"], blocks [1], reasons and messages [(8, 0)]
    its second: stored 3 writes: [StartRun { run: 2 }, PodChanged { pod_id: "id-1" }]
      pod Some((2, Running)), specs ["spec-1"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    an older statement, which asks for a stop: stored 0 writes: [PodChanged { pod_id: "id-1" }]
      pod Some((2, Running)), specs ["spec-1"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    a restart with a new spec: stored 2 writes: [StopRun { run: 2, reason: "replaced" }, PodChanged { pod_id: "id-1" }]
      pod Some((3, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    its second run ended: stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
      pod Some((3, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (8, 0)]
    its third: stored 3 writes: [StartRun { run: 3 }, PodChanged { pod_id: "id-1" }]
      pod Some((3, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (8, 0), (0, 0)]
    the first run's address freed: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      pod Some((3, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (8, 0), (0, 0)]
    the first run removed, whose spec the second ran: stored 1 writes: [RunRemoved { namespace: "shop", pod: "web", run: 1 }]
      pod Some((3, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    a restart with the first spec: stored 1 writes: [StopRun { run: 3, reason: "replaced" }, PodChanged { pod_id: "id-1" }]
      pod Some((4, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    the second run's address freed: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      pod Some((4, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(8, 0), (0, 0)]
    the second run removed, whose spec the pod names: stored 1 writes: [RunRemoved { namespace: "shop", pod: "web", run: 2 }]
      pod Some((4, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(0, 0)]
    the block of its addresses given up: stored 0 writes: []
      pod Some((4, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(0, 0)]
    a removal that no one asked for: refused: the pod `id-1` is not being removed
      pod Some((4, Running)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(0, 0)]
    its release: stored 1 writes: [PodChanged { pod_id: "id-1" }, StopRun { run: 3, reason: "stopped" }, RemovePod { pod_id: "id-1" }]
      pod Some((4, Removed)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(0, 0)]
    a restart while it is removed: stored 0 writes: [PodChanged { pod_id: "id-1" }]
      pod Some((4, Removed)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(0, 0)]
    its third run ended, for a reason that is no word: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      pod Some((4, Removed)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(4096, 4096)]
    its removal, while that run holds an address: refused: a run of the pod `id-1` is live or holds a pair of addresses
      pod Some((4, Removed)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(4096, 4096)]
    that address freed: stored 2 writes: [PodChanged { pod_id: "id-1" }, BlockEmptied { block: 1 }]
      pod Some((4, Removed)), specs ["spec-1", "spec-2"], blocks [1], reasons and messages [(4096, 4096)]
    its removal: stored 4 writes: [RunRemoved { namespace: "shop", pod: "web", run: 3 }, PodGone { pod_id: "id-1" }]
      pod None, specs [], blocks [1], reasons and messages []
    "#);
    Ok(())
}

/// What pamird's start does with each live run, after a restart of the machine
/// and after a restart of pamird alone, and with what an ended run left: a pair
/// of addresses not yet freed, and a block being given up. The pair of a run
/// that the start itself ends is to be freed too. A stop, a restart, and a
/// removal that pamird's own restart cut go on: each run that they were to end
/// is stopped, and not taken up. A run that was starting is stopped too where a
/// container of it runs, and is not ended before.
#[test]
fn plans_pamirds_start() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    hand(&mut state, settings());
    let mut seen = String::new();
    for change in [
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        WorkerChange::Desire {
            pod: pod("always", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Always,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::Desire {
            pod: pod("never", "id-2", 1, "spec-2", DesiredState::Running),
            spec: Some(spec(
                "spec-2",
                "id-2",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::Desire {
            pod: pod("starting", "id-3", 1, "spec-3", DesiredState::Running),
            spec: Some(spec(
                "spec-3",
                "id-3",
                RestartPolicy::Never,
                NetworkMode::Internet,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::Desire {
            pod: pod("removing", "id-4", 1, "spec-4", DesiredState::Running),
            spec: Some(spec(
                "spec-4",
                "id-4",
                RestartPolicy::Always,
                NetworkMode::None,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::RunRunning { run: 1, now: at(2) },
        WorkerChange::RunRunning { run: 2, now: at(2) },
        WorkerChange::EndRun {
            run: 4,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(2),
        },
        WorkerChange::Release {
            pod_id: "id-4".to_owned(),
        },
        WorkerChange::HoldNamespaceConfig(namespace_config("edge", 1)),
        WorkerChange::Desire {
            pod: Pod {
                namespace: "edge".to_owned(),
                ..pod("freed", "id-5", 1, "spec-5", DesiredState::Running)
            },
            spec: Some(spec(
                "spec-5",
                "id-5",
                RestartPolicy::Never,
                NetworkMode::Internet,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::EndRun {
            run: 5,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(2),
        },
        WorkerChange::FreeAddress { run: 5 },
        WorkerChange::Desire {
            pod: pod("ended", "id-6", 1, "spec-6", DesiredState::Running),
            spec: Some(spec(
                "spec-6",
                "id-6",
                RestartPolicy::Never,
                NetworkMode::Internet,
                false,
            )),
            start: start_at(1),
        },
        WorkerChange::EndRun {
            run: 6,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(2),
        },
    ] {
        hand(&mut state, change);
    }
    let begun = |id: &str, name: &str| WorkerChange::Desire {
        pod: pod(name, id, 1, &format!("spec-{id}"), DesiredState::Running),
        spec: Some(spec(
            &format!("spec-{id}"),
            id,
            RestartPolicy::Always,
            NetworkMode::None,
            false,
        )),
        start: start_at(1),
    };
    for change in [
        begun("id-7", "stopping"),
        begun("id-8", "restarting"),
        begun("id-9", "releasing"),
        WorkerChange::RunRunning { run: 7, now: at(2) },
        WorkerChange::RunRunning { run: 8, now: at(2) },
        WorkerChange::RunRunning { run: 9, now: at(2) },
        WorkerChange::Desire {
            pod: pod("stopping", "id-7", 1, "spec-id-7", DesiredState::Stopped),
            spec: None,
            start: start_at(3),
        },
        WorkerChange::Desire {
            pod: pod("restarting", "id-8", 2, "spec-id-8", DesiredState::Running),
            spec: None,
            start: start_at(3),
        },
        WorkerChange::Release {
            pod_id: "id-9".to_owned(),
        },
    ] {
        hand(&mut state, change);
    }
    for (label, running, restarted) in [
        ("pamird restarted", BTreeSet::from([1, 7, 8, 9]), false),
        (
            "pamird restarted, with a container of the starting run running",
            BTreeSet::from([1, 3, 7, 8, 9]),
            false,
        ),
        ("the machine restarted", BTreeSet::new(), true),
    ] {
        let plan = start_plan(&state, &running, restarted, at(9));
        writeln!(seen, "{label}:")?;
        for change in &plan.changes {
            writeln!(seen, "  {change:?}")?;
        }
        writeln!(
            seen,
            "  taken up {:?}, stopping {:?}, freeing {:?}, giving up {:?}, removals {:?}, due {:?}",
            plan.taken_up, plan.stopping, plan.freeing, plan.giving_up, plan.removals, plan.due
        )?;
        let mut after = state.clone();
        for change in plan.changes {
            writeln!(seen, "  {}", hand(&mut after, change))?;
        }
    }
    assert_snapshot!(seen, @r#"
    pamird restarted:
      EndRun { run: 2, reason: "lost", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 3, reason: "interrupted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      taken up [1], stopping [(7, "stopped"), (8, "replaced"), (9, "stopped")], freeing [6, 3], giving up [2], removals ["id-4", "id-9"], due []
      stored 1 writes: [PodChanged { pod_id: "id-2" }]
      stored 1 writes: [PodChanged { pod_id: "id-3" }]
    pamird restarted, with a container of the starting run running:
      EndRun { run: 2, reason: "lost", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      taken up [1], stopping [(3, "interrupted"), (7, "stopped"), (8, "replaced"), (9, "stopped")], freeing [6], giving up [2], removals ["id-4", "id-9"], due []
      stored 1 writes: [PodChanged { pod_id: "id-2" }]
    the machine restarted:
      EndRun { run: 1, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 2, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 3, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 7, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 8, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      EndRun { run: 9, reason: "machine-restarted", message: "", now: Timestamp { seconds: 9, nanos: 0 } }
      taken up [], stopping [], freeing [6, 3], giving up [2], removals ["id-4", "id-9"], due []
      stored 1 writes: [PodChanged { pod_id: "id-1" }, RunDue { pod_id: "id-1" }]
      stored 1 writes: [PodChanged { pod_id: "id-2" }]
      stored 1 writes: [PodChanged { pod_id: "id-3" }]
      stored 1 writes: [PodChanged { pod_id: "id-7" }]
      stored 1 writes: [PodChanged { pod_id: "id-8" }, RunDue { pod_id: "id-8" }]
      stored 1 writes: [PodChanged { pod_id: "id-9" }]
    "#);
    Ok(())
}

/// The state is the same whatever order its records' writes come in, since a
/// start applies every stored record in the store's order: the runs whose
/// time counts among them, which are all but a pod's latest.
#[test]
fn applies_writes_in_any_order() -> Result<(), Box<dyn Error>> {
    let mut state = WorkerState::default();
    let mut writes = Vec::new();
    for change in [
        settings(),
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        WorkerChange::HoldWorkerConfig(WorkerConfig {
            generation: 1,
            ..WorkerConfig::default()
        }),
        WorkerChange::Desire {
            pod: pod("api", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Always,
                NetworkMode::Internet,
                true,
            )),
            start: start_at(1),
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(2),
        },
        WorkerChange::FreeAddress { run: 1 },
        WorkerChange::BeginRun {
            pod_id: "id-1".to_owned(),
            start: start_at(3),
        },
        WorkerChange::EndRun {
            run: 2,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(4),
        },
        WorkerChange::FreeAddress { run: 2 },
        WorkerChange::BeginRun {
            pod_id: "id-1".to_owned(),
            start: start_at(5),
        },
    ] {
        let (_, made) = Worker::decide(&state, change).map_err(|refusal| refusal.to_string())?;
        for write in &made {
            Worker::apply(&mut state, write, 0);
        }
        writes.extend(made);
    }
    // The records the writes leave, one put a key, applied in reverse.
    let mut records: Vec<WorkerRecord> = Vec::new();
    for write in writes {
        if let Write::Put(record) = write {
            records.retain(|kept| {
                pamir_database::Record::key(kept) != pamir_database::Record::key(&record)
            });
            records.push(record);
        }
    }
    let mut reversed = WorkerState::default();
    for record in records.iter().rev() {
        Worker::apply(&mut reversed, &Write::Put(record.clone()), 0);
    }
    assert_eq!(described(&reversed), described(&state));
    let mut stored = WorkerState::default();
    for record in records {
        Worker::apply(&mut stored, &Write::Put(record), 0);
    }
    assert_snapshot!(
        format!("{:?}", state.removable_runs()),
        @r#"{"shop": {(2, 0, 1), (4, 0, 2)}}"#
    );
    assert_eq!(reversed.removable_runs(), state.removable_runs());
    assert_eq!(stored.removable_runs(), state.removable_runs());
    assert_eq!(
        reversed
            .held_pairs(1)
            .map(|held| held.iter().copied().collect::<Vec<_>>()),
        state
            .held_pairs(1)
            .map(|held| held.iter().copied().collect::<Vec<_>>())
    );
    let key = PodKey {
        namespace: "shop".to_owned(),
        name: "api".to_owned(),
    };
    assert_eq!(
        reversed.pods_named(&key).collect::<Vec<_>>(),
        state.pods_named(&key).collect::<Vec<_>>()
    );
    Ok(())
}

/// The worker's records in a store: each kind read back after the store is
/// closed and opened again, and a run's number not given again after its pod
/// is removed and made again under its name, nor after the store is opened
/// again.
#[tokio::test(flavor = "current_thread")]
async fn keeps_its_records_in_a_store() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let mut seen = String::new();
    let threads = TestThreads::default();
    let (database, _) =
        Database::<Worker>::open(&threads, "worker-db", Settings::new(directory.path())).await?;
    for change in [
        settings(),
        WorkerChange::RecordForwarding { was_off: true },
        WorkerChange::HoldWorkerConfig(WorkerConfig {
            generation: 1,
            ..WorkerConfig::default()
        }),
        WorkerChange::HoldNamespaceConfig(namespace_config("shop", 1)),
        WorkerChange::Desire {
            pod: pod("api", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec(
                "spec-1",
                "id-1",
                RestartPolicy::Never,
                NetworkMode::Internet,
                true,
            )),
            start: start_at(1),
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(2),
        },
        WorkerChange::FreeAddress { run: 1 },
        WorkerChange::Release {
            pod_id: "id-1".to_owned(),
        },
        WorkerChange::FinishRemoval {
            pod_id: "id-1".to_owned(),
        },
        WorkerChange::Desire {
            pod: pod("api", "id-2", 1, "spec-2", DesiredState::Running),
            spec: Some(spec(
                "spec-2",
                "id-2",
                RestartPolicy::Never,
                NetworkMode::Internet,
                true,
            )),
            start: start_at(3),
        },
        WorkerChange::Desire {
            pod: pod("cache", "id-3", 1, "spec-3", DesiredState::Running),
            spec: Some(spec(
                "spec-3",
                "id-3",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(3),
        },
        WorkerChange::Desire {
            pod: pod("cache", "id-4", 1, "spec-4", DesiredState::Running),
            spec: Some(spec(
                "spec-4",
                "id-4",
                RestartPolicy::Never,
                NetworkMode::None,
                false,
            )),
            start: start_at(3),
        },
    ] {
        match database.change(change).await {
            Outcome::Stored(effects) => writeln!(seen, "stored: {effects:?}")?,
            Outcome::Refused(refusal) => writeln!(seen, "refused: {refusal}")?,
            Outcome::NotStored(not_stored) => writeln!(seen, "not stored: {not_stored:?}")?,
        }
    }
    let before = described(database.snapshot().state());
    drop(database);
    threads.finish().await;
    let threads = TestThreads::default();
    let (database, opened) =
        Database::<Worker>::open(&threads, "worker-db", Settings::new(directory.path())).await?;
    writeln!(seen, "{opened:?}")?;
    let snapshot = database.snapshot();
    let state = snapshot.state();
    writeln!(
        seen,
        "the same after an open: {}",
        described(state) == before
    )?;
    writeln!(
        seen,
        "forwarding was off: {:?}, worker config {:?}, namespaces {:?}, blocks {:?}",
        state.machine().forwarding_was_off,
        state.worker_config().map(|config| config.generation),
        state.namespace_configs().keys().collect::<Vec<_>>(),
        state.address_blocks().keys().collect::<Vec<_>>()
    )?;
    match database
        .change(WorkerChange::EndRun {
            run: 2,
            reason: "exited".to_owned(),
            message: String::new(),
            now: at(4),
        })
        .await
    {
        Outcome::Stored(_) => {}
        Outcome::Refused(refusal) => writeln!(seen, "refused: {refusal}")?,
        Outcome::NotStored(not_stored) => writeln!(seen, "not stored: {not_stored:?}")?,
    }
    match database
        .change(WorkerChange::Desire {
            pod: pod("api", "id-2", 2, "spec-2", DesiredState::Running),
            spec: None,
            start: start_at(5),
        })
        .await
    {
        Outcome::Stored(effects) => writeln!(seen, "after the open: {effects:?}")?,
        Outcome::Refused(refusal) => writeln!(seen, "refused: {refusal}")?,
        Outcome::NotStored(not_stored) => writeln!(seen, "not stored: {not_stored:?}")?,
    }
    seen.push_str(&described(database.snapshot().state()));
    drop(database);
    threads.finish().await;
    assert_snapshot!(seen, @r#"
    stored: []
    stored: []
    stored: [WorkerConfigChanged]
    stored: [NamespaceConfigChanged { namespace: "shop" }]
    stored: [StartRun { run: 1 }, PodChanged { pod_id: "id-1" }]
    stored: [PodChanged { pod_id: "id-1" }]
    stored: [PodChanged { pod_id: "id-1" }, BlockEmptied { block: 1 }]
    stored: [PodChanged { pod_id: "id-1" }, RemovePod { pod_id: "id-1" }]
    stored: [RunRemoved { namespace: "shop", pod: "api", run: 1 }, PodGone { pod_id: "id-1" }]
    stored: [StartRun { run: 2 }, PodChanged { pod_id: "id-2" }]
    stored: [StartRun { run: 3 }, PodChanged { pod_id: "id-3" }]
    stored: [PodChanged { pod_id: "id-3" }, StopRun { run: 3, reason: "stopped" }, RemovePod { pod_id: "id-3" }, PodChanged { pod_id: "id-4" }]
    Opened { found: 2 }
    the same after an open: true
    forwarding was off: Some(true), worker config Some(1), namespaces ["shop"], blocks [1, 2]
    after the open: [StartRun { run: 4 }, PodChanged { pod_id: "id-2" }]
    pod shop.api id-2 generation 2 Running spec spec-2
    pod shop.cache id-3 generation 1 Removed spec spec-3
    pod shop.cache id-4 generation 1 Running spec spec-4
    run 2 of id-2 generation 1 Ended "exited" address Some((2, 0)) containers netshim:Created:0:None app:Created:0:None
    run 3 of id-3 generation 1 Starting "" address None containers app:Created:0:None
    run 4 of id-2 generation 2 Starting "" address Some((2, 1)) containers netshim:Created:0:None app:Created:0:None
    id block 32256 of shop, mapped by [3, 4]
    "#);
    Ok(())
}
