//! Integration tests of `pamird`: both roles real, on stores in temporary
//! directories, joined by the in-memory pipe.

use std::{error::Error, fmt::Write as _, fs, pin::pin, time::UNIX_EPOCH};

use insta::assert_snapshot;
use pamir_control::{directories::Places, role::ControlRole};
use pamir_database::{Database, Settings, TestDisk};
use pamir_grpc_transport::sync::{Handed, Handoff};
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
use pamir_registry_api::schema::{
    self as registry_schema, registry_service_server::RegistryService,
};
use pamir_relay_api::schema::{self as relay_schema, relay_service_server::RelayService};
use pamir_service_lifecycle::{Clock, TestThreads, socket::bind};
use pamir_worker::role::{Facts, WorkerRole};
use pamir_worker_api::{client, serve};
use pamird::join;
use prost_types::Timestamp;
use rustix::process::{getgid, getuid};
use tempfile::{tempdir, tempdir_in};
use tokio::{io::duplex, net::UnixStream, select, spawn, task::yield_now, time::pause};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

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
    // A unix socket's path holds at most 107 bytes, more than the target
    // directory's path leaves.
    let sockets = tempdir()?;
    let places = Places {
        registry_socket: sockets.path().join("registry-api.sock"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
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
    writeln!(
        seen,
        "in step, the registry's socket is there: {}",
        places.registry_socket.exists()
    )?;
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
    writeln!(seen, "the pod runner's steps: {}", taken.join(", "))?;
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
    assert_snapshot!(seen, @r#"
    in step, the registry's socket is there: true
    the pod runner's steps: StartRun { run: 2 }, StopRun { run: 1, reason: "stopped" }, RemovePod { pod_id: "id-stray" }
    a pod started after the join: run 3
    the worker has cache at generation 1 Running, latest run Some((3, Starting))
    the worker has stray at generation 1 Removed, latest run Some((1, Starting))
    the worker has web at generation 1 Running, latest run Some((2, Starting))
    the control role holds web's status at generation 1, run Some((2, Starting))
    statuses of the configs: the worker's at Some(1), [("edge", 1, Some(32257)), ("shop", 1, Some(32256))]
    the worker's namespaces once one is removed: ["shop"]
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
        registry_socket: directory.path().join("registry-api.sock"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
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
        registry_socket: directory.path().join("registry-api.sock"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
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
        registry_socket: directory.path().join("registry-api.sock"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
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
        let first = client(pamir_grpc_transport::client(control_end).await?);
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
        let second = client(pamir_grpc_transport::client(control_end).await?);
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
    // The test stands in for the pod runner.
    while let Some(step) = steps.recv().await {
        writeln!(seen, "the pod runner: {step:?}")?;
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
    the pod runner: WorkerConfigChanged
    the pod runner: NamespaceConfigChanged { namespace: "shop" }
    the pod runner: StartRun { run: 1 }
    the pod runner: StopRun { run: 1, reason: "stopped" }
    the pod runner: RemovePod { pod_id: "id-1" }
    a start once it is gone: Stored([SendPod { pod_id: "id-3" }, PodChanged { pod_id: "id-3" }])
    "#);
    drop(control);
    drop(worker);
    drop(steps);
    threads.finish().await;
    Ok(())
}

/// A relay that hands each sync stream over to the test.
struct FakeRelay(Handoff<Streaming<relay_schema::SyncRequest>, relay_schema::SyncResponse>);

#[tonic::async_trait]
impl RelayService for FakeRelay {
    async fn get_relay(
        &self,
        request: Request<relay_schema::GetRelayRequest>,
    ) -> Result<Response<relay_schema::GetRelayResponse>, Status> {
        if request.into_inner().schema_hash != pamir_relay_api::SCHEMA_HASH {
            return Err(Status::failed_precondition("pamird has another schema"));
        }
        Ok(Response::new(relay_schema::GetRelayResponse {
            release: "fake".to_owned(),
            schema_hash: pamir_relay_api::SCHEMA_HASH.to_vec(),
        }))
    }

    type SyncStream = ReceiverStream<Result<relay_schema::SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<relay_schema::SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        self.0.hand(request.into_inner()).map(Response::new)
    }
}

/// A registry that hands each sync stream over to the test.
struct FakeRegistry(
    Handoff<Streaming<registry_schema::SyncRequest>, registry_schema::SyncResponse>,
);

#[tonic::async_trait]
impl RegistryService for FakeRegistry {
    async fn get_registry(
        &self,
        request: Request<registry_schema::GetRegistryRequest>,
    ) -> Result<Response<registry_schema::GetRegistryResponse>, Status> {
        if request.into_inner().schema_hash != pamir_registry_api::SCHEMA_HASH {
            return Err(Status::failed_precondition("pamird has another schema"));
        }
        Ok(Response::new(registry_schema::GetRegistryResponse {
            release: "fake".to_owned(),
            schema_hash: pamir_registry_api::SCHEMA_HASH.to_vec(),
        }))
    }

    type SyncStream = ReceiverStream<Result<registry_schema::SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<registry_schema::SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        self.0.hand(request.into_inner()).map(Response::new)
    }
}

/// A pamird started again over the same stores tells a relay and a registry
/// what the one before it did. The first is given a namespace and two pods, of
/// which one has a running run, and neither service. The roles come into step
/// without them. The second pamird is given nothing, and lists the namespace
/// and the running run from its stores.
#[tokio::test(flavor = "current_thread")]
async fn lists_the_same_after_a_restart() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let mut seen = String::new();
    let mut lists = Vec::new();
    // The namespace's id is random.
    let mut id = String::new();
    for first in [true, false] {
        // A unix socket's path holds at most 107 bytes, more than the target
        // directory's path leaves.
        let sockets = tempdir()?;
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
                content_directory: "/var/lib/containerd/content".to_owned(),
                snapshots_directory: "/var/lib/containerd/snapshots".to_owned(),
                ..Facts::default()
            },
            clock,
            directory.path().join("logs"),
        )?;
        let places = Places {
            registry_socket: sockets.path().join("registry-api.sock"),
            namespaces: directory.path().join("ns"),
            socket_user: getuid().as_raw(),
            socket_group: getgid().as_raw(),
        };
        fs::create_dir_all(&places.namespaces)?;
        let control = ControlRole::new(control_store, clock, places.clone(), "test".to_owned());
        worker.tell_relay_of_running_runs();
        let relay_socket = sockets.path().join("relay-api.sock");
        let keeping = spawn(worker.clone().keep_relay(bind(&relay_socket, 0o600, None)?));
        if first {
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
            for name in ["web", "cache"] {
                control
                    .hand(ControlChange::Start(Start {
                        key: PodKey {
                            namespace: "shop".to_owned(),
                            name: name.to_owned(),
                        },
                        manager: Manager::Operator,
                        spec: spec(),
                        pod_id: format!("id-{name}"),
                        spec_id: format!("id-{name}-spec"),
                        now: Timestamp::default(),
                    }))
                    .await;
            }
        }
        let joined = join(control.clone(), worker.clone()).await?;
        control.wait_in_step(true).await;
        if first {
            // The test stands in for the pod runner, which says of one run that
            // it runs, and tells the relay of it.
            let run = loop {
                if let Effect::StartRun { run } = steps.recv().await.ok_or("the steps ended")?
                    && worker
                        .database()
                        .snapshot()
                        .state()
                        .run(run)
                        .map(|run| &*run.pod_id)
                        == Some("id-web")
                {
                    break run;
                }
            };
            let now = worker.now();
            worker.hand(WorkerChange::RunRunning { run, now }).await;
            worker.tell_relay(run);
        }
        let (handoff, mut relay_streams) = Handoff::new();
        spawn(pamir_relay_api::serve(
            UnixStream::connect(&relay_socket).await?,
            FakeRelay(handoff),
        ));
        let (handoff, mut registry_streams) = Handoff::new();
        spawn(pamir_registry_api::serve(
            UnixStream::connect(&places.registry_socket).await?,
            FakeRegistry(handoff),
        ));
        let Handed { mut incoming, .. } = relay_streams.recv().await.ok_or("no stream")?;
        let mut list = Vec::new();
        while let Some(message) = incoming.message().await? {
            let last = matches!(
                message.statement,
                Some(relay_schema::sync_request::Statement::Complete(_))
            );
            list.push(format!("the relay: {:?}", message.statement));
            if last {
                break;
            }
        }
        let Handed { mut incoming, .. } = registry_streams.recv().await.ok_or("no stream")?;
        while let Some(message) = incoming.message().await? {
            let last = matches!(
                message.statement,
                Some(registry_schema::sync_request::Statement::Complete(_))
            );
            if let Some(registry_schema::sync_request::Statement::Namespace(namespace)) =
                &message.statement
            {
                id.clone_from(&namespace.id);
            }
            list.push(format!("the registry: {:?}", message.statement));
            if last {
                break;
            }
        }
        lists.push(list);
        keeping.abort();
        drop(joined);
        drop(control);
        drop(worker);
        threads.finish().await;
    }
    writeln!(seen, "{}", lists[0].join("\n").replace(&id, "its id"))?;
    writeln!(seen, "the same after a restart: {}", lists[0] == lists[1])?;
    assert_snapshot!(seen, @r#"
    the relay: Some(Machine(Machine { generation: 0, published_ports: [], connection_limits: Some(ConnectionLimits { connections: Some(150000), tenant_connections: Some(128000), published_port_connections: Some(4096), pipes: Some(37500) }), output_limits: Some(OutputLimits { rate_bytes: Some(1048576), size_bytes: Some(10000000) }) }))
    the relay: Some(Namespace(Namespace { namespace: "shop", api_callers: [], registry_callers: [], resolvers: [], pod_connection_limit: Some(1024) }))
    the relay: Some(Pod(Pod { namespace: "shop", name: "web", run_number: 2, manager: Operator, labels: {}, netshim_wire_format: None, egress_proxy: None, listeners: [], upstreams: [], containers: ["app"], address: None }))
    the relay: Some(Complete(Complete))
    the registry: Some(Machine(Machine { reserve_bytes: Some(5000000000), content_directory: "/var/lib/containerd/content", snapshots_directory: "/var/lib/containerd/snapshots" }))
    the registry: Some(Namespace(Namespace { namespace: "shop", keys: [], limits: Some(Limits { push_bytes: None, repository_bytes: None, namespace_bytes: None }), id: "its id" }))
    the registry: Some(Complete(Complete))
    the same after a restart: true
    "#);
    Ok(())
}

/// pamird ends where the registry's socket cannot be bound, and names it, as it
/// does for the socket of the relay: the roles could not come into step without
/// it. Here the directory for the socket is missing.
#[tokio::test(flavor = "current_thread")]
async fn ends_with_why_the_roles_cannot_sync() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let sockets = tempdir()?;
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
    let clock = Clock::new(UNIX_EPOCH);
    let (worker, _steps) = WorkerRole::new(
        &threads,
        worker_store,
        Facts {
            content_directory: "/var/lib/containerd/content".to_owned(),
            snapshots_directory: "/var/lib/containerd/snapshots".to_owned(),
            ..Facts::default()
        },
        clock,
        directory.path().join("logs"),
    )?;
    let control = ControlRole::new(
        control_store,
        clock,
        Places {
            registry_socket: sockets.path().join("missing/registry-api.sock"),
            namespaces: directory.path().join("ns"),
            socket_user: getuid().as_raw(),
            socket_group: getgid().as_raw(),
        },
        "test".to_owned(),
    );
    let mut joined = join(control.clone(), worker.clone()).await?;
    let ended = joined.ended().await.to_string();
    let sockets_path = sockets.path().to_string_lossy();
    assert_snapshot!(ended.replace(&*sockets_path, ""), @"the roles can sync no more: `/missing/registry-api.sock` could not be bound: No such file or directory (os error 2)");
    drop(joined);
    drop(control);
    drop(worker);
    threads.finish().await;
    Ok(())
}
