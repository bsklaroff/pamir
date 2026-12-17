//! The worker role served on the in-memory pipe, with the test as the
//! control role: it sends what the worker should hold, reads what the worker
//! says, and hands the facts the engine would find.

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    pin::pin,
    thread,
    time::{Duration, UNIX_EPOCH},
};

use insta::assert_snapshot;
use pamir_database::{Database, Outcome, Settings, TestDisk};
use pamir_records::{
    shared::schema::{
        Container, DesiredState, Manager, NamespaceConfig, NetworkMode, Pod, PodSpec,
        RestartPolicy, UnboundPort,
    },
    worker::{Effect, RunStart, Worker, WorkerChange},
};
use pamir_service_lifecycle::{Clock, TestThreads};
use pamir_worker::role::{Facts, WorkerRole};
use pamir_worker_api::{
    client,
    schema::{
        Complete, DesiredPod, GetWorkerRequest, ListPodRunsRequest, PodRemoved, SyncRequest,
        SyncResponse, list_pod_runs_response, sync_request, sync_response,
    },
    serve,
};
use prost_types::{Duration as ProtoDuration, Timestamp};
use tempfile::tempdir_in;
use tokio::{
    io::duplex,
    select, spawn,
    sync::mpsc,
    task::yield_now,
    time::{advance, pause},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;

/// The settings that pamird applies at its start, before anything else.
fn settings() -> WorkerChange {
    WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: "2113929216-2130706431".to_owned(),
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
        created_at: None,
    }
}

fn spec(id: &str, pod_id: &str, image: &str) -> PodSpec {
    PodSpec {
        id: id.to_owned(),
        pod_id: pod_id.to_owned(),
        runtime: "runsc".to_owned(),
        network: NetworkMode::None.into(),
        restart: RestartPolicy::Never.into(),
        containers: vec![Container {
            name: "app".to_owned(),
            image: image.to_owned(),
            ..Container::default()
        }],
        ..PodSpec::default()
    }
}

fn statement(statement: sync_request::Statement) -> SyncRequest {
    SyncRequest {
        statement: Some(statement),
    }
}

fn desired(pod: Pod, spec: Option<PodSpec>) -> SyncRequest {
    statement(sync_request::Statement::DesiredPod(DesiredPod {
        pod: Some(pod),
        spec,
    }))
}

/// A line of what the worker said.
async fn next(stream: &mut Streaming<SyncResponse>) -> Result<String, Box<dyn Error>> {
    let Some(response) = stream.message().await? else {
        return Ok("the stream ended".to_owned());
    };
    Ok(match response.statement {
        Some(sync_response::Statement::WorkerStatus(status)) => {
            format!("worker at generation {}", status.generation)
        }
        Some(sync_response::Statement::NamespaceStatus(status)) => format!(
            "namespace {} at generation {}, problems {:?}",
            status.namespace, status.generation, status.problems
        ),
        Some(sync_response::Statement::PodStatus(status)) => format!(
            "pod {} at generation {} {:?}, run {:?}",
            status.pod_id,
            status.generation,
            status.desired_state(),
            status
                .run
                .map(|run| (run.number, run.generation, run.state(), run.end_reason))
        ),
        Some(sync_response::Statement::Complete(_)) => "complete".to_owned(),
        Some(sync_response::Statement::PodGone(gone)) => format!("gone {}", gone.pod_id),
        None => "nothing".to_owned(),
    })
}

/// The steps the engine was handed since it last looked.
fn steps(queue: &mut mpsc::UnboundedReceiver<Effect>) -> String {
    let mut taken = Vec::new();
    while let Ok(step) = queue.try_recv() {
        taken.push(format!("{step:?}"));
    }
    taken.join(", ")
}

/// Waits for `future` without letting the runtime idle, since an idle runtime
/// moves tokio's paused clock to its next timer, such as a retention sweep's
/// or the store's watch on stalls.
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

/// The worker kept in step over two sync streams: the list that opens the
/// first, a pod asked for and reported once stored, the same statement twice
/// making one run, a new generation with a new spec making a new run once the
/// engine ends the last, an older statement changing nothing, a stop, a
/// removal reported gone, a pod the worker refuses, which stops nothing after
/// it, and at the second
/// stream's mark a pod the control role no longer names removed. The kept
/// runs are read back with the spec each ran from.
#[tokio::test(flavor = "current_thread")]
async fn keeps_a_worker_in_step() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    let (role, mut queue) = WorkerRole::new(
        &threads,
        database,
        Facts {
            release: "test".to_owned(),
            netshim_wire_format: 1,
            ..Facts::default()
        },
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, role.clone()));
    let mut worker = client(control_end).await?;
    let mut seen = String::new();
    let facts = worker
        .get_worker(GetWorkerRequest::default())
        .await?
        .into_inner();
    writeln!(
        seen,
        "worker {} at revision {}, records version {}",
        facts.release, facts.revision, facts.records_version
    )?;

    let (requests, outgoing) = mpsc::channel(16);
    let mut stream = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    writeln!(seen, "first sync stream:")?;
    writeln!(seen, "  {}", next(&mut stream).await?)?;
    writeln!(seen, "  {}", next(&mut stream).await?)?;
    let shop = NamespaceConfig {
        namespace: "shop".to_owned(),
        generation: 1,
        ..NamespaceConfig::default()
    };
    let first = pod("web", "id-1", 1, "spec-1", DesiredState::Running);
    requests
        .send(statement(sync_request::Statement::NamespaceConfig(shop)))
        .await?;
    requests
        .send(statement(sync_request::Statement::Complete(Complete {})))
        .await?;
    writeln!(
        seen,
        "the list, naming the namespace: {}",
        next(&mut stream).await?
    )?;
    writeln!(seen, "  engine: {}", steps(&mut queue))?;
    for (label, request) in [
        (
            "a pod",
            desired(first.clone(), Some(spec("spec-1", "id-1", "sha256:aa"))),
        ),
        ("the same again", desired(first.clone(), None)),
        (
            "a new generation with a new spec",
            desired(
                pod("web", "id-1", 2, "spec-2", DesiredState::Running),
                Some(spec("spec-2", "id-1", "sha256:bb")),
            ),
        ),
    ] {
        requests.send(request).await?;
        writeln!(seen, "{label}: {}", next(&mut stream).await?)?;
        writeln!(seen, "  engine: {}", steps(&mut queue))?;
    }
    for change in [
        WorkerChange::EndRun {
            run: 1,
            reason: "replaced".to_owned(),
            message: String::new(),
            now: role.now(),
        },
        WorkerChange::BeginRun {
            pod_id: "id-1".to_owned(),
            start: RunStart {
                now: role.now(),
                netshim_wire_format: 1,
            },
        },
    ] {
        role.hand(change).await;
        writeln!(seen, "the engine's fact: {}", next(&mut stream).await?)?;
        writeln!(seen, "  engine: {}", steps(&mut queue))?;
    }
    // Nothing is said of a pod that is refused, so what is read next is of the
    // statement after it.
    requests
        .send(desired(
            Pod {
                namespace: "none".to_owned(),
                ..pod("db", "id-3", 1, "spec-3", DesiredState::Running)
            },
            Some(spec("spec-3", "id-3", "sha256:cc")),
        ))
        .await?;
    for (label, request) in [
        (
            "an older statement, after a pod in a namespace the worker lacks",
            desired(first.clone(), None),
        ),
        (
            "a stop",
            desired(pod("web", "id-1", 2, "spec-2", DesiredState::Stopped), None),
        ),
        (
            "another pod",
            desired(
                pod("cache", "id-2", 1, "spec-4", DesiredState::Running),
                Some(spec("spec-4", "id-2", "sha256:dd")),
            ),
        ),
        (
            "the first pod removed",
            statement(sync_request::Statement::PodRemoved(PodRemoved {
                pod_id: "id-1".to_owned(),
            })),
        ),
    ] {
        requests.send(request).await?;
        writeln!(seen, "{label}: {}", next(&mut stream).await?)?;
        writeln!(seen, "  engine: {}", steps(&mut queue))?;
    }
    let mut runs = worker
        .list_pod_runs(ListPodRunsRequest {
            pod_id: "id-1".to_owned(),
        })
        .await?
        .into_inner();
    while let Some(record) = runs.message().await? {
        match record.record {
            Some(list_pod_runs_response::Record::PodSpec(spec)) => writeln!(
                seen,
                "kept spec {} of image {:?}",
                spec.id,
                spec.containers
                    .first()
                    .map(|container| container.image.clone())
            )?,
            Some(list_pod_runs_response::Record::PodRun(run)) => writeln!(
                seen,
                "kept run {} of spec {}, {:?}",
                run.number,
                run.spec_id,
                run.state()
            )?,
            None => writeln!(seen, "kept nothing")?,
        }
    }
    for change in [
        WorkerChange::EndRun {
            run: 2,
            reason: "stopped".to_owned(),
            message: String::new(),
            now: role.now(),
        },
        WorkerChange::FinishRemoval {
            pod_id: "id-1".to_owned(),
        },
    ] {
        role.hand(change).await;
        writeln!(seen, "the engine's fact: {}", next(&mut stream).await?)?;
    }
    drop(requests);
    writeln!(seen, "the first stream: {}", next(&mut stream).await?)?;

    let (requests, outgoing) = mpsc::channel(16);
    let mut stream = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    writeln!(seen, "second sync stream:")?;
    for _ in 0..4 {
        writeln!(seen, "  {}", next(&mut stream).await?)?;
    }
    requests
        .send(statement(sync_request::Statement::Complete(Complete {})))
        .await?;
    writeln!(
        seen,
        "the mark, naming no pod: {}",
        next(&mut stream).await?
    )?;
    // The mark drops the namespace the control role did not name too, before
    // it releases the pod.
    let mut taken = Vec::new();
    while let Some(step) = queue.recv().await {
        taken.push(format!("{step:?}"));
        if let Effect::RemovePod { .. } = step {
            break;
        }
    }
    writeln!(seen, "  engine: {}", taken.join(", "))?;
    assert_snapshot!(seen, @r#"
    worker test at revision 1, records version 2
    first sync stream:
      worker at generation 0
      complete
    the list, naming the namespace: namespace shop at generation 1, problems []
      engine: NamespaceConfigChanged { namespace: "shop" }
    a pod: pod id-1 at generation 1 Running, run Some((1, 1, Starting, ""))
      engine: StartRun { run: 1 }
    the same again: pod id-1 at generation 1 Running, run Some((1, 1, Starting, ""))
      engine: 
    a new generation with a new spec: pod id-1 at generation 2 Running, run Some((1, 1, Starting, ""))
      engine: StopRun { run: 1, reason: "replaced" }
    the engine's fact: pod id-1 at generation 2 Running, run Some((1, 1, Ended, "replaced"))
      engine: RunDue { pod_id: "id-1" }
    the engine's fact: pod id-1 at generation 2 Running, run Some((2, 2, Starting, ""))
      engine: StartRun { run: 2 }
    an older statement, after a pod in a namespace the worker lacks: pod id-1 at generation 2 Running, run Some((2, 2, Starting, ""))
      engine: 
    a stop: pod id-1 at generation 2 Stopped, run Some((2, 2, Starting, ""))
      engine: StopRun { run: 2, reason: "stopped" }
    another pod: pod id-2 at generation 1 Running, run Some((3, 1, Starting, ""))
      engine: StartRun { run: 3 }
    the first pod removed: pod id-1 at generation 2 Removed, run Some((2, 2, Starting, ""))
      engine: StopRun { run: 2, reason: "stopped" }, RemovePod { pod_id: "id-1" }
    kept spec spec-1 of image Some("sha256:aa")
    kept run 1 of spec spec-1, Ended
    kept spec spec-2 of image Some("sha256:bb")
    kept run 2 of spec spec-2, Starting
    the engine's fact: pod id-1 at generation 2 Removed, run Some((2, 2, Ended, "stopped"))
    the engine's fact: gone id-1
    the first stream: the stream ended
    second sync stream:
      worker at generation 0
      namespace shop at generation 1, problems []
      pod id-2 at generation 1 Running, run Some((3, 1, Starting, ""))
      complete
    the mark, naming no pod: pod id-2 at generation 1 Removed, run Some((3, 1, Starting, ""))
      engine: NamespaceConfigDropped { namespace: "shop" }, StopRun { run: 3, reason: "stopped" }, RemovePod { pod_id: "id-2" }
    "#);
    drop(requests);
    drop(stream);
    drop(worker);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The worker's retention sweep, with tokio's clock moved: an ended run that
/// is not its pod's latest goes after its namespace's time, with its output,
/// and the pod's latest run stays. Output that no run names, as a pamird that
/// was cut short leaves, is removed at a start, and that of a run is kept.
#[tokio::test(flavor = "current_thread")]
async fn removes_runs_whose_time_is_up() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    pause();
    let logs = directory.path().join("logs");
    let (role, _queue) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH + Duration::from_secs(1000)),
        logs.clone(),
    )?;
    let output = logs.join("shop.job.1");
    fs::create_dir_all(&output)?;
    fs::write(output.join("app.stdout"), "printed\n")?;
    let mut seen = String::new();
    for change in [
        WorkerChange::HoldNamespaceConfig(NamespaceConfig {
            namespace: "shop".to_owned(),
            generation: 1,
            ended_run_retention: Some(ProtoDuration {
                seconds: 60,
                nanos: 0,
            }),
            ..NamespaceConfig::default()
        }),
        WorkerChange::Desire {
            pod: pod("job", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(spec("spec-1", "id-1", "sha256:aa")),
            start: RunStart {
                now: role.now(),
                netshim_wire_format: 1,
            },
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: role.now(),
        },
        WorkerChange::Desire {
            pod: pod("job", "id-1", 2, "spec-1", DesiredState::Running),
            spec: None,
            start: RunStart {
                now: role.now(),
                netshim_wire_format: 1,
            },
        },
        WorkerChange::EndRun {
            run: 2,
            reason: "exited".to_owned(),
            message: String::new(),
            now: role.now(),
        },
    ] {
        if let Outcome::Refused(refusal) = without_idling(role.hand(change)).await {
            writeln!(seen, "refused: {refusal}")?;
        }
    }
    let stray = logs.join("shop.gone.9");
    fs::create_dir_all(stray.join("within"))?;
    fs::create_dir(logs.join("lost+found"))?;
    fs::create_dir(logs.join("shop.gone.9.old"))?;
    without_idling(role.remove_stray_output()).await;
    writeln!(
        seen,
        "stray output left: {}, that of a run: {}, other entries: {} {}",
        stray.exists(),
        output.exists(),
        logs.join("lost+found").exists(),
        logs.join("shop.gone.9.old").exists()
    )?;
    let keeping = spawn(role.clone().sweep_runs());
    // The sweep sets its timer by the clock as it stands, before the clock
    // moves.
    yield_now().await;
    let runs = |role: &WorkerRole| -> Vec<u64> {
        role.database()
            .snapshot()
            .state()
            .runs()
            .keys()
            .copied()
            .collect()
    };
    advance(Duration::from_secs(59)).await;
    yield_now().await;
    // A sweep that fired too early has handed its change by now, and the
    // store answers changes in the order handed, so once a change handed
    // after it is answered, and the file thread has done what it was handed,
    // the removal would show.
    without_idling(role.hand(WorkerChange::DropNamespaceConfig {
        namespace: "none".to_owned(),
    }))
    .await;
    without_idling(role.files_done()).await;
    writeln!(
        seen,
        "after 59 s: runs {:?}, output kept {}",
        runs(&role),
        output.exists()
    )?;
    let mut records = role.database().watch();
    records.borrow_and_update();
    advance(Duration::from_secs(2)).await;
    // The sweep's change is answered by the store's thread, which tokio's
    // clock does not run, so the test waits for the records to change. The
    // sweep then acts on the answer and hands the file thread the run's
    // output, so the test waits until the file thread has removed it. The
    // runtime may idle now: a timer is due at the next millisecond, and
    // nothing later than the sweep's time changes what this shows.
    records.changed().await?;
    writeln!(seen, "after 61 s: runs {:?}", runs(&role))?;
    while output.exists() {
        role.files_done().await;
        yield_now().await;
    }
    keeping.abort();
    assert_snapshot!(seen, @"
    stray output left: false, that of a run: true, other entries: true true
    after 59 s: runs [1, 2], output kept true
    after 61 s: runs [2]
    ");
    drop(role);
    threads.finish().await;
    Ok(())
}

/// What the engine tells the role beside the records: the relay's reason for
/// no longer carrying a run, how long the pod waits before the next, and the
/// published ports the relay could not bind. A status carries what was said of
/// the pod's latest run alone: once a new run begins, it carries nothing of
/// the last one's, and it carries a wait only while the pod waits, and not
/// once it is stopped. What the engine says of an earlier run, or of one
/// whose pod is gone, is dropped. The new run's change is acted on though its
/// caller goes away once it is handed.
#[tokio::test(flavor = "current_thread")]
async fn says_what_the_engine_holds_of_the_latest_run() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    let (role, _queue) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    let start = RunStart {
        now: role.now(),
        netshim_wire_format: 1,
    };
    let mut always = spec("spec-1", "id-1", "sha256:aa");
    always.restart = RestartPolicy::Always.into();
    for change in [
        WorkerChange::HoldNamespaceConfig(NamespaceConfig {
            namespace: "shop".to_owned(),
            generation: 1,
            ..NamespaceConfig::default()
        }),
        WorkerChange::Desire {
            pod: pod("web", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(always),
            start: start.clone(),
        },
    ] {
        role.hand(change).await;
    }
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, role.clone()));
    let mut worker = client(control_end).await?;
    let (_requests, outgoing) = mpsc::channel(16);
    let mut stream = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    while next(&mut stream).await? != "complete" {}
    let mut seen = String::new();
    let mut said = async |label: &str| -> Result<(), Box<dyn Error>> {
        let statement = stream
            .message()
            .await?
            .and_then(|response| response.statement);
        match statement {
            Some(sync_response::Statement::PodStatus(status)) => writeln!(
                seen,
                "{label}: run {:?}, relay {:?}, waiting until {:?}",
                status.run.map(|run| (run.number, run.state())),
                status.relay_failure,
                status.waiting_until.map(|until| until.seconds)
            )?,
            Some(sync_response::Statement::WorkerStatus(status)) => writeln!(
                seen,
                "{label}: unbound, with messages of these lengths: {:?}",
                status
                    .unbound_ports
                    .iter()
                    .map(|port| (port.port, port.message.len()))
                    .collect::<Vec<_>>()
            )?,
            other => writeln!(seen, "{label}: {other:?}")?,
        }
        Ok(())
    };
    let until = Timestamp {
        seconds: 5,
        nanos: 0,
    };
    let failure = "the relay stopped carrying the run".to_owned();
    role.remember(1, Some(until), Some(failure.clone()));
    said("the relay gave up on run 1").await?;
    role.hand(WorkerChange::EndRun {
        run: 1,
        reason: "exited".to_owned(),
        message: String::new(),
        now: role.now(),
    })
    .await;
    said("run 1 ended").await?;
    role.hand(WorkerChange::Desire {
        pod: pod("web", "id-1", 1, "spec-1", DesiredState::Stopped),
        spec: None,
        start: start.clone(),
    })
    .await;
    said("the pod stopped").await?;
    {
        let mut call = pin!(role.hand(WorkerChange::Desire {
            pod: pod("web", "id-1", 2, "spec-1", DesiredState::Running),
            spec: None,
            start,
        }));
        select! {
            biased;
            _ = &mut call => return Err("the caller waited".into()),
            () = async {} => {}
        }
    }
    said("run 2 began, and its caller left").await?;
    role.remember(2, None, Some(failure.clone()));
    said("the relay gave up on run 2").await?;
    role.remember(1, Some(until), None);
    role.remember(9, Some(until), Some(failure));
    role.hand(WorkerChange::RunRunning {
        run: 2,
        now: role.now(),
    })
    .await;
    said("run 2 is running, after late words of others").await?;
    role.set_unbound_ports(vec![UnboundPort {
        address: "127.0.0.1".to_owned(),
        port: 5000,
        message: "x".repeat(5000),
    }]);
    said("a port unbound").await?;
    assert_snapshot!(seen, @r#"
    the relay gave up on run 1: run Some((1, Starting)), relay "the relay stopped carrying the run", waiting until None
    run 1 ended: run Some((1, Ended)), relay "the relay stopped carrying the run", waiting until Some(5)
    the pod stopped: run Some((1, Ended)), relay "the relay stopped carrying the run", waiting until None
    run 2 began, and its caller left: run Some((2, Starting)), relay "", waiting until None
    the relay gave up on run 2: run Some((2, Starting)), relay "the relay stopped carrying the run", waiting until None
    run 2 is running, after late words of others: run Some((2, Running)), relay "the relay stopped carrying the run", waiting until None
    a port unbound: unbound, with messages of these lengths: [(5000, 4096)]
    "#);
    drop(role);
    Ok(())
}

/// The engine is told of each step in the order the store took the changes,
/// whoever handed them: the engine begins a run between two statements of the
/// control role, the later of which stops the pod, and it hears of the run's
/// start before its stop. The loop does nothing else until all three are
/// stored, so their answers are all there when it goes on.
#[tokio::test(flavor = "current_thread")]
async fn tells_the_engine_in_the_stores_order() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")).test_disk(disk.clone()),
    )
    .await?;
    database.change(settings()).await;
    let (role, mut queue) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    let start = RunStart {
        now: role.now(),
        netshim_wire_format: 1,
    };
    let shop = |generation: u64| NamespaceConfig {
        namespace: "shop".to_owned(),
        generation,
        ..NamespaceConfig::default()
    };
    let mut always = spec("spec-1", "id-1", "sha256:aa");
    always.restart = RestartPolicy::Always.into();
    for change in [
        WorkerChange::HoldNamespaceConfig(shop(1)),
        WorkerChange::Desire {
            pod: pod("web", "id-1", 1, "spec-1", DesiredState::Running),
            spec: Some(always),
            start: start.clone(),
        },
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: role.now(),
        },
    ] {
        role.hand(change).await;
    }
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, role.clone()));
    let mut worker = client(control_end).await?;
    let (requests, outgoing) = mpsc::channel(16);
    let mut stream = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    while next(&mut stream).await? != "complete" {}
    for request in [
        statement(sync_request::Statement::NamespaceConfig(shop(1))),
        desired(pod("web", "id-1", 1, "spec-1", DesiredState::Running), None),
        statement(sync_request::Statement::Complete(Complete {})),
    ] {
        requests.send(request).await?;
    }
    next(&mut stream).await?;
    steps(&mut queue);
    // Nothing is answered until all three changes are handed, so the order in
    // which the loop learns of them is not the order they were answered in.
    disk.stall();
    requests
        .send(statement(sync_request::Statement::NamespaceConfig(shop(2))))
        .await?;
    while !disk.stalls_a_sync() {
        yield_now().await;
    }
    let beginning = spawn({
        let role = role.clone();
        async move {
            role.hand(WorkerChange::BeginRun {
                pod_id: "id-1".to_owned(),
                start,
            })
            .await
        }
    });
    yield_now().await;
    requests
        .send(desired(
            pod("web", "id-1", 1, "spec-1", DesiredState::Stopped),
            None,
        ))
        .await?;
    // The worker answers a call only after it has read what came before it on
    // the connection. The first call may overtake the statement on its way
    // into the connection, and the second may not.
    for _ in 0..2 {
        worker.get_worker(GetWorkerRequest::default()).await?;
    }
    disk.go_on();
    while role
        .database()
        .snapshot()
        .state()
        .pod("id-1")
        .is_none_or(|pod| pod.desired_state() == DesiredState::Running)
    {
        thread::yield_now();
    }
    let mut seen = String::new();
    writeln!(
        seen,
        "begun: {}",
        matches!(beginning.await?, Outcome::Stored(_))
    )?;
    let mut taken = Vec::new();
    while taken.len() < 3 {
        let step = queue.recv().await.ok_or("the steps ended")?;
        taken.push(format!("{step:?}"));
    }
    writeln!(seen, "{}", taken.join("\n"))?;
    assert_snapshot!(seen, @r#"
    begun: true
    NamespaceConfigChanged { namespace: "shop" }
    StartRun { run: 2 }
    StopRun { run: 2, reason: "stopped" }
    "#);
    drop(role);
    Ok(())
}

/// A stream that opens takes the place of the one before, whose connection may
/// not yet be known to be gone. A pod's start sent on the earlier stream, after
/// the worker said on the later one that the pod is gone, is not read.
#[tokio::test(flavor = "current_thread")]
async fn reads_nothing_from_a_stream_that_was_replaced() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    let (role, queue) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, role.clone()));
    let mut worker = client(control_end).await?;
    let list = [
        statement(sync_request::Statement::NamespaceConfig(NamespaceConfig {
            namespace: "shop".to_owned(),
            generation: 1,
            ..NamespaceConfig::default()
        })),
        statement(sync_request::Statement::Complete(Complete {})),
    ];
    let mut seen = String::new();
    let (earlier, outgoing) = mpsc::channel(8);
    let mut replaced = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    for request in list.clone() {
        earlier.send(request).await?;
    }
    for _ in 0..3 {
        writeln!(seen, "the earlier stream: {}", next(&mut replaced).await?)?;
    }
    let (later, outgoing) = mpsc::channel(8);
    let mut stream = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    for request in list {
        later.send(request).await?;
    }
    later
        .send(statement(sync_request::Statement::PodRemoved(PodRemoved {
            pod_id: "id-1".to_owned(),
        })))
        .await?;
    for _ in 0..5 {
        writeln!(seen, "the later stream: {}", next(&mut stream).await?)?;
    }
    // The earlier stream is over for its reader, so the send may fail.
    let _ = earlier
        .send(desired(
            pod("web", "id-1", 1, "spec-1", DesiredState::Running),
            Some(spec("spec-1", "id-1", "sha256:aa")),
        ))
        .await;
    writeln!(
        seen,
        "the earlier stream has ended: {}",
        replaced.message().await?.is_none()
    )?;
    // The worker answers in order, so a start it had read would come first.
    later
        .send(statement(sync_request::Statement::PodRemoved(PodRemoved {
            pod_id: "id-2".to_owned(),
        })))
        .await?;
    writeln!(seen, "the later stream: {}", next(&mut stream).await?)?;
    writeln!(
        seen,
        "pods: {}",
        role.database().snapshot().state().pods().len()
    )?;
    assert_snapshot!(seen, @"
    the earlier stream: worker at generation 0
    the earlier stream: complete
    the earlier stream: namespace shop at generation 1, problems []
    the later stream: worker at generation 0
    the later stream: namespace shop at generation 1, problems []
    the later stream: complete
    the later stream: namespace shop at generation 1, problems []
    the later stream: gone id-1
    the earlier stream has ended: true
    the later stream: gone id-2
    pods: 0
    ");
    drop((role, queue));
    threads.finish().await;
    Ok(())
}
