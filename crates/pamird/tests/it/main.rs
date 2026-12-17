//! Integration tests of `pamird`: both roles real, on stores in temporary
//! directories, joined by the in-memory pipe.

use std::{collections::BTreeSet, error::Error, fmt::Write as _, fs, pin::pin, time::UNIX_EPOCH};

use insta::assert_snapshot;
use pamir_control::{files::Places, role::ControlRole};
use pamir_database::{Database, Settings, TestDisk};
use pamir_records::{
    control::{
        Configuration, Control, ControlChange, ControlEffect, Removal, Start, schema::Namespace,
    },
    shared::{
        PodKey,
        schema::{
            Container, DesiredState, Manager, NamespaceConfig, NamespaceStatus, NetworkMode, Pod,
            PodSpec, PodStatus, RestartPolicy, WorkerConfig,
        },
    },
    worker::{Effect, RunStart, Worker, WorkerChange},
};
use pamir_service_lifecycle::{Clock, TestThreads};
use pamir_worker::role::{Facts, WorkerRole};
use pamir_worker_api::{client, serve};
use pamird::join;
use prost_types::Timestamp;
use rustix::process::{getgid, getuid};
use tempfile::tempdir_in;
use tokio::{io::duplex, select, spawn, task::yield_now, time::pause};

/// The settings that pamird applies at its start, before anything else.
fn settings() -> WorkerChange {
    WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: "2113929216-2130706431".to_owned(),
    }
}

fn spec() -> PodSpec {
    PodSpec {
        runtime: "runsc".to_owned(),
        network: NetworkMode::None.into(),
        restart: RestartPolicy::Never.into(),
        containers: vec![Container {
            name: "app".to_owned(),
            image: format!("sha256:{}", "a".repeat(64)),
            ..Container::default()
        }],
        ..PodSpec::default()
    }
}

/// Awaits `future` while the runtime never idles, so that tokio's paused clock
/// stands still. A paused clock moves to the next timer whenever the runtime
/// idles, as it does while a store's thread works.
async fn without_idling<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    loop {
        select! {
            biased;
            output = &mut future => return output,
            () = yield_now() => {}
        }
    }
}

/// The roles brought into step at the join, with a pod in the worker role's
/// store that the control role does not ask for, which the worker removes,
/// and a pod the control role started before the join, which the worker
/// stores and begins a run of. The control role then holds the worker's
/// status of it, and a pod started after the join reaches the worker as it
/// is stored.
#[tokio::test(flavor = "current_thread")]
async fn joins_its_roles() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (control_store, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("control")),
    )
    .await?;
    let (worker_store, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("worker")),
    )
    .await?;
    worker_store.change(settings()).await;
    let clock = Clock::new(UNIX_EPOCH);
    let (worker, mut steps) = WorkerRole::new(
        &threads,
        worker_store,
        Facts {
            release: "test".to_owned(),
            netshim_wire_format: 1,
            content_directory: "/var/lib/containerd/content".to_owned(),
            snapshots_directory: "/var/lib/containerd/snapshots".to_owned(),
            ..Facts::default()
        },
        clock,
        directory.path().join("logs"),
    )?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let control = ControlRole::new(control_store, clock, places.clone(), "test".to_owned());
    for change in [
        WorkerChange::HoldNamespaceConfig(NamespaceConfig {
            namespace: "shop".to_owned(),
            generation: 1,
            ..NamespaceConfig::default()
        }),
        WorkerChange::Desire {
            pod: Pod {
                namespace: "shop".to_owned(),
                name: "stray".to_owned(),
                id: "id-stray".to_owned(),
                manager: Manager::Tenant.into(),
                generation: 1,
                spec_id: "spec-stray".to_owned(),
                desired_state: DesiredState::Running.into(),
                created_at: None,
            },
            spec: Some(PodSpec {
                id: "spec-stray".to_owned(),
                pod_id: "id-stray".to_owned(),
                ..spec()
            }),
            start: RunStart {
                now: worker.now(),
                netshim_wire_format: 1,
            },
        },
    ] {
        worker.hand(change).await;
    }
    control
        .configure(Configuration {
            namespaces: vec![Namespace {
                namespace_config: Some(NamespaceConfig {
                    namespace: "shop".to_owned(),
                    ..NamespaceConfig::default()
                }),
                ..Namespace::default()
            }],
            worker_config: Some(WorkerConfig::default()),
            ..Configuration::default()
        })
        .await?;
    let start = |name: &str, id: &str| {
        ControlChange::Start(Start {
            key: PodKey {
                namespace: "shop".to_owned(),
                name: name.to_owned(),
            },
            manager: Manager::Operator,
            spec: spec(),
            pod_id: id.to_owned(),
            spec_id: format!("{id}-spec"),
            now: Timestamp::default(),
        })
    };
    control.hand(start("web", "id-web")).await;
    // Drain the steps of the worker's own changes before the join.
    while steps.try_recv().is_ok() {}
    let mut events = control.watch();
    let joined = join(control.clone(), worker.clone()).await?;
    control.wait_in_step(true).await;
    let mut seen = String::new();
    let mut taken = Vec::new();
    while taken.len() < 3 {
        let Some(step) = steps.recv().await else {
            break;
        };
        match &step {
            Effect::StartRun { .. } | Effect::RemovePod { .. } | Effect::StopRun { .. } => {
                taken.push(format!("{step:?}"));
            }
            Effect::PodChanged { .. }
            | Effect::PodGone { .. }
            | Effect::PodRefused { .. }
            | Effect::RunDue { .. }
            | Effect::RunRemoved { .. }
            | Effect::BlockEmptied { .. }
            | Effect::WorkerConfigChanged
            | Effect::NamespaceConfigChanged { .. }
            | Effect::NamespaceConfigDropped { .. }
            | Effect::NamespaceStatusChanged { .. } => {}
        }
    }
    writeln!(seen, "the engine's steps: {}", taken.join(", "))?;
    loop {
        if let ControlEffect::PodChanged { pod_id } = events.recv().await?
            && pod_id == "id-web"
            && control
                .database()
                .snapshot()
                .state()
                .status("id-web")
                .is_some()
        {
            break;
        }
    }
    control.hand(start("cache", "id-cache")).await;
    loop {
        if let Effect::StartRun { run } = steps.recv().await.ok_or("the steps ended")? {
            writeln!(seen, "a pod started after the join: run {run}")?;
            break;
        }
    }
    let snapshot = worker.database().snapshot();
    for pod in snapshot.state().pods().values() {
        writeln!(
            seen,
            "the worker has {} at generation {} {:?}, latest run {:?}",
            pod.name,
            pod.generation,
            pod.desired_state(),
            snapshot
                .state()
                .latest_run(&pod.id)
                .map(|run| (run.number, run.state()))
        )?;
    }
    let status = control
        .database()
        .snapshot()
        .state()
        .status("id-web")
        .cloned()
        .ok_or("no status of web")?;
    writeln!(
        seen,
        "the control role holds web's status at generation {}, run {:?}",
        status.generation,
        status.run.map(|run| (run.number, run.state()))
    )?;
    // A namespace made and removed while the roles are in step.
    let mut held = control.database().watch();
    control
        .configure(Configuration {
            namespaces: vec![Namespace {
                namespace_config: Some(NamespaceConfig {
                    namespace: "edge".to_owned(),
                    ..NamespaceConfig::default()
                }),
                ..Namespace::default()
            }],
            ..Configuration::default()
        })
        .await?;
    let reported = held
        .wait_for(|snapshot| {
            let state = snapshot.state();
            state.namespace_statuses().contains_key("edge")
                && state
                    .worker_status()
                    .is_some_and(|status| status.generation == 1)
        })
        .await?
        .clone();
    writeln!(
        seen,
        "statuses of the configs: the worker's at {:?}, {:?}",
        reported
            .state()
            .worker_status()
            .map(|status| status.generation),
        reported
            .state()
            .namespace_statuses()
            .values()
            .map(|status| (&status.namespace, status.generation, status.id_block))
            .collect::<Vec<_>>()
    )?;
    control
        .configure(Configuration {
            removed_namespaces: vec!["edge".to_owned()],
            ..Configuration::default()
        })
        .await?;
    let configs = worker
        .database()
        .watch()
        .wait_for(|snapshot| snapshot.state().namespace_config("edge").is_none())
        .await?
        .state()
        .namespace_configs()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    writeln!(
        seen,
        "the worker's namespaces once one is removed: {configs:?}"
    )?;
    writeln!(
        seen,
        "the registry's files: {:?}",
        fs::read_dir(&places.registry)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<BTreeSet<_>, _>>()?
    )?;
    assert_snapshot!(seen, @r#"
    the engine's steps: StartRun { run: 2 }, StopRun { run: 1, reason: "stopped" }, RemovePod { pod_id: "id-stray" }
    a pod started after the join: run 3
    the worker has cache at generation 1 Running, latest run Some((3, Starting))
    the worker has stray at generation 1 Removed, latest run Some((1, Starting))
    the worker has web at generation 1 Running, latest run Some((2, Starting))
    the control role holds web's status at generation 1, run Some((2, Starting))
    statuses of the configs: the worker's at Some(1), [("edge", 1, Some(32257)), ("shop", 1, Some(32256))]
    the worker's namespaces once one is removed: ["shop"]
    the registry's files: {"machine.json", "namespace.shop.json"}
    "#);
    drop(joined);
    drop(control);
    drop(worker);
    threads.finish().await;
    Ok(())
}

/// A worker store removed while pamird is stopped: the control role holds a
/// pod that restarts by itself, with a status the earlier store reported,
/// and the new worker store holds nothing. At the join the worker lists
/// nothing, and the control role asks for the pod again with its spec, after
/// the namespace's config it needs. The worker makes the pod and begins a
/// run, and the control role keeps the pod.
#[tokio::test(flavor = "current_thread")]
async fn makes_again_what_a_new_worker_store_lost() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (control_store, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("control")),
    )
    .await?;
    let (worker_store, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("worker")),
    )
    .await?;
    worker_store.change(settings()).await;
    let clock = Clock::new(UNIX_EPOCH);
    let (worker, mut steps) = WorkerRole::new(
        &threads,
        worker_store,
        Facts::default(),
        clock,
        directory.path().join("logs"),
    )?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let control = ControlRole::new(control_store, clock, places, "test".to_owned());
    control
        .configure(Configuration {
            namespaces: vec![Namespace {
                namespace_config: Some(NamespaceConfig {
                    namespace: "shop".to_owned(),
                    ..NamespaceConfig::default()
                }),
                ..Namespace::default()
            }],
            ..Configuration::default()
        })
        .await?;
    for change in [
        ControlChange::Start(Start {
            key: PodKey {
                namespace: "shop".to_owned(),
                name: "web".to_owned(),
            },
            manager: Manager::Operator,
            spec: PodSpec {
                restart: RestartPolicy::Always.into(),
                ..spec()
            },
            pod_id: "id-web".to_owned(),
            spec_id: "id-web-spec".to_owned(),
            now: Timestamp::default(),
        }),
        ControlChange::TakePodStatus(PodStatus {
            pod_id: "id-web".to_owned(),
            generation: 1,
            desired_state: DesiredState::Running.into(),
            spec_id: "id-web-spec".to_owned(),
            ..PodStatus::default()
        }),
    ] {
        control.hand(change).await;
    }
    let mut events = control.watch();
    let joined = join(control.clone(), worker.clone()).await?;
    control.wait_in_step(true).await;
    let mut seen = String::new();
    loop {
        if let Effect::StartRun { run } = steps.recv().await.ok_or("the steps ended")? {
            writeln!(seen, "the worker began run {run}")?;
            break;
        }
    }
    loop {
        match events.recv().await? {
            ControlEffect::PodChanged { pod_id }
                if control
                    .database()
                    .snapshot()
                    .state()
                    .status(&pod_id)
                    .is_some_and(|status| status.run.is_some()) =>
            {
                break;
            }
            ControlEffect::PodChanged { .. }
            | ControlEffect::SendWorkerConfig
            | ControlEffect::SendNamespaceConfig { .. }
            | ControlEffect::SendNamespaceRemoved { .. }
            | ControlEffect::SendPod { .. }
            | ControlEffect::SendPodRemoved { .. }
            | ControlEffect::PodRemoved { .. }
            | ControlEffect::AlreadyStarted { .. }
            | ControlEffect::ConfigChanged => {}
        }
    }
    let snapshot = control.database().snapshot();
    let status = snapshot
        .state()
        .status("id-web")
        .cloned()
        .unwrap_or_default();
    writeln!(
        seen,
        "the control role holds web: {}, its status at generation {}, run {:?}",
        snapshot.state().pod_by_id("id-web").is_some(),
        status.generation,
        status.run.map(|run| (run.number, run.state()))
    )?;
    assert_snapshot!(seen, @"
    the worker began run 1
    the control role holds web: true, its status at generation 1, run Some((1, Starting))
    ");
    drop(joined);
    drop(control);
    drop(worker);
    threads.finish().await;
    Ok(())
}

/// A change that the worker's store refuses for a full disk ends the sync
/// stream: the worker ends it with the reason, and pamird resyncs after a
/// pause. The resync after the disk has room says everything again, so
/// the worker makes the pod whose start it could not store. The pod's spec is
/// large, so that its records need more of the disk than the store's file
/// has. tokio's clock is paused, so the pause before a resync takes no time.
#[tokio::test(flavor = "current_thread")]
async fn resyncs_after_a_full_disk() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (control_store, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("control")),
    )
    .await?;
    let (worker_store, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("worker")).test_disk(disk.clone()),
    )
    .await?;
    worker_store.change(settings()).await;
    pause();
    let clock = Clock::new(UNIX_EPOCH);
    let (worker, mut steps) = WorkerRole::new(
        &threads,
        worker_store,
        Facts::default(),
        clock,
        directory.path().join("logs"),
    )?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let control = ControlRole::new(control_store, clock, places, "test".to_owned());
    control
        .configure(Configuration {
            namespaces: vec![Namespace {
                namespace_config: Some(NamespaceConfig {
                    namespace: "shop".to_owned(),
                    ..NamespaceConfig::default()
                }),
                ..Namespace::default()
            }],
            ..Configuration::default()
        })
        .await?;
    let joined = join(control.clone(), worker.clone()).await?;
    control.wait_in_step(true).await;
    let mut seen = String::new();
    disk.fill();
    control
        .hand(ControlChange::Start(Start {
            key: PodKey {
                namespace: "shop".to_owned(),
                name: "web".to_owned(),
            },
            manager: Manager::Operator,
            spec: PodSpec {
                restart: RestartPolicy::Always.into(),
                containers: vec![Container {
                    name: "app".to_owned(),
                    image: format!("sha256:{}", "a".repeat(64)),
                    environment: [("LARGE".to_owned(), "x".repeat(100_000))].into(),
                    ..Container::default()
                }],
                ..spec()
            },
            pod_id: "id-web".to_owned(),
            spec_id: "id-web-spec".to_owned(),
            now: Timestamp::default(),
        }))
        .await;
    // The stream ends once the worker's store refuses the pod's commit. The
    // resync waits a second after it, so the disk has room by then.
    control.wait_in_step(false).await;
    writeln!(
        seen,
        "with the disk full, the worker holds web: {}, in step: {}",
        worker.database().snapshot().state().pod("id-web").is_some(),
        control.in_step()
    )?;
    disk.make_room();
    // While tokio's clock stands still, no resync comes. One that did not wait
    // would have the control role's store take all of the worker's statuses
    // within these turns.
    without_idling(async {
        for _ in 0..20 {
            for _ in 0..50 {
                yield_now().await;
            }
            control
                .hand(ControlChange::TakeNamespaceStatus(
                    NamespaceStatus::default(),
                ))
                .await;
        }
    })
    .await;
    writeln!(
        seen,
        "with room, before the wait is over, in step: {}",
        control.in_step()
    )?;
    loop {
        if let Effect::StartRun { run } = steps.recv().await.ok_or("the steps ended")? {
            writeln!(seen, "with room, the resync began run {run}")?;
            break;
        }
    }
    assert_snapshot!(seen, @"
    with the disk full, the worker holds web: false, in step: false
    with room, before the wait is over, in step: false
    with room, the resync began run 1
    ");
    drop(joined);
    drop(control);
    drop(worker);
    threads.finish().await;
    Ok(())
}

/// A pod that a caller stops and removes while the worker's slow disk is still
/// storing its start, and while no stream is open. The worker's next full sync
/// does not name the pod, since it is not yet on disk. The control role keeps
/// the pod, and its name, until the worker has stored it, taken it down, and
/// said that it is gone.
#[tokio::test(flavor = "current_thread")]
async fn keeps_a_pod_that_the_worker_is_still_storing() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (control_store, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("control")),
    )
    .await?;
    let (worker_store, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("worker")).test_disk(disk.clone()),
    )
    .await?;
    worker_store.change(settings()).await;
    let clock = Clock::new(UNIX_EPOCH);
    let (worker, mut steps) = WorkerRole::new(
        &threads,
        worker_store,
        Facts::default(),
        clock,
        directory.path().join("logs"),
    )?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let control = ControlRole::new(control_store, clock, places, "test".to_owned());
    control
        .configure(Configuration {
            namespaces: vec![Namespace {
                namespace_config: Some(NamespaceConfig {
                    namespace: "shop".to_owned(),
                    ..NamespaceConfig::default()
                }),
                ..Namespace::default()
            }],
            ..Configuration::default()
        })
        .await?;
    let key = PodKey {
        namespace: "shop".to_owned(),
        name: "web".to_owned(),
    };
    let start = |id: &str| {
        ControlChange::Start(Start {
            key: key.clone(),
            manager: Manager::Operator,
            spec: spec(),
            pod_id: id.to_owned(),
            spec_id: format!("{id}-spec"),
            now: Timestamp::default(),
        })
    };
    let mut seen = String::new();

    let (control_end, worker_end) = duplex(64 * 1024);
    let serving = spawn(serve(worker_end, worker.clone()));
    let syncing = spawn({
        let control = control.clone();
        let first = client(control_end).await?;
        async move { control.sync(first).await.is_err() }
    });
    // The worker has the namespace on disk before the disk is slow.
    let mut watched = worker.database().watch();
    watched
        .wait_for(|snapshot| snapshot.state().namespace_config("shop").is_some())
        .await?;
    disk.stall();
    control.hand(start("id-1")).await;
    while !disk.stalls_a_sync() {
        yield_now().await;
    }
    serving.abort();
    writeln!(seen, "the first stream broke: {}", syncing.await?)?;
    control.hand(ControlChange::Stop { key: key.clone() }).await;
    control
        .hand(ControlChange::Remove {
            key: key.clone(),
            by: Removal::Caller,
        })
        .await;

    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, worker.clone()));
    spawn({
        let control = control.clone();
        let second = client(control_end).await?;
        async move { control.sync(second).await.is_err() }
    });
    control.wait_in_step(true).await;
    writeln!(
        seen,
        "in step again, with {} pods at the worker: {:?}",
        worker.database().snapshot().state().pods().len(),
        control
            .database()
            .snapshot()
            .state()
            .pod(&key)
            .map(|pod| (pod.id.clone(), pod.desired_state()))
    )?;
    writeln!(
        seen,
        "a start under the name: {:?}",
        control.hand(start("id-2")).await
    )?;

    let mut events = control.watch();
    disk.go_on();
    // The test stands in for the engine.
    while let Some(step) = steps.recv().await {
        writeln!(seen, "the engine: {step:?}")?;
        match step {
            Effect::StopRun { run, reason } => {
                worker
                    .hand(WorkerChange::EndRun {
                        run,
                        reason,
                        message: String::new(),
                        now: Timestamp::default(),
                    })
                    .await;
            }
            Effect::RemovePod { pod_id } => {
                worker.hand(WorkerChange::FinishRemoval { pod_id }).await;
                break;
            }
            Effect::StartRun { .. }
            | Effect::PodChanged { .. }
            | Effect::PodGone { .. }
            | Effect::PodRefused { .. }
            | Effect::RunDue { .. }
            | Effect::RunRemoved { .. }
            | Effect::BlockEmptied { .. }
            | Effect::WorkerConfigChanged
            | Effect::NamespaceConfigChanged { .. }
            | Effect::NamespaceConfigDropped { .. }
            | Effect::NamespaceStatusChanged { .. } => {}
        }
    }
    while !matches!(events.recv().await?, ControlEffect::PodRemoved { .. }) {}
    writeln!(
        seen,
        "a start once it is gone: {:?}",
        control.hand(start("id-3")).await
    )?;
    assert_snapshot!(seen, @r#"
    the first stream broke: true
    in step again, with 0 pods at the worker: Some(("id-1", Removed))
    a start under the name: Refused(BeingRemoved { key: PodKey { namespace: "shop", name: "web" } })
    the engine: WorkerConfigChanged
    the engine: NamespaceConfigChanged { namespace: "shop" }
    the engine: StartRun { run: 1 }
    the engine: StopRun { run: 1, reason: "stopped" }
    the engine: RemovePod { pod_id: "id-1" }
    a start once it is gone: Stored([SendPod { pod_id: "id-3" }, PodChanged { pod_id: "id-3" }])
    "#);
    drop(control);
    drop(worker);
    drop(steps);
    threads.finish().await;
    Ok(())
}
