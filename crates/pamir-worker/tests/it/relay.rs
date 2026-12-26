//! The worker role's end of the relay API, with the test as the relay: it dials
//! the worker role's socket, serves the service that the API's schema generates
//! on the connection, reads what the worker says, and answers.

use std::{
    error::Error,
    fmt::Write as _,
    future::poll_fn,
    path::Path,
    pin::pin,
    task::Poll,
    thread,
    time::{Duration, UNIX_EPOCH},
};

use insta::assert_snapshot;
use pamir_database::{Database, Settings};
use pamir_grpc_transport::sync::{Handed, Handoff, MOST_CHANGES};
use pamir_records::{
    control::fill_worker_config,
    shared::{
        PodKey,
        schema::{
            Container, DesiredState, Listener, Manager, NamespaceConfig, NamespaceRegistry,
            NetworkMode, PathListener, Pod, PodSpec, PublishedPort, RestartPolicy, WorkerConfig,
            listener, published_port,
        },
    },
    worker::{RunStart, Worker, WorkerChange},
};
use pamir_relay_api::{
    SCHEMA_HASH,
    schema::{
        Applied, Complete, Failed, GetRelayRequest, GetRelayResponse, MachineStatus, NetshimReady,
        RunStatus, SyncRequest, SyncResponse, UnboundPort, relay_service_server::RelayService,
        run_status::State, sync_request, sync_response::Statement,
    },
    serve,
};
use pamir_service_lifecycle::{Clock, TestThreads, socket::bind};
use pamir_worker::role::{Facts, WorkerRole};
use pamir_worker_api::schema::{
    SyncResponse as WorkerResponse, sync_response::Statement as WorkerStatement,
};
use prost_types::Timestamp;
use tempfile::{tempdir, tempdir_in};
use tokio::{
    io::duplex,
    join,
    net::UnixStream,
    select, spawn,
    sync::mpsc::{self, UnboundedReceiver},
    task::{JoinHandle, unconstrained, yield_now},
    time::{advance, pause},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use tracing::subscriber::set_default;

use crate::{logged::Logged, serving::without_idling};

/// A sync stream as the fake relay hands it over.
type Stream = Handed<Streaming<SyncRequest>, SyncResponse>;

/// A relay that says it has the schema `schema_hash`, and hands each sync
/// stream over to the test. It answers no pamird that does not say its own.
struct FakeRelay {
    schema_hash: [u8; 32],
    streams: Handoff<Streaming<SyncRequest>, SyncResponse>,
}

#[tonic::async_trait]
impl RelayService for FakeRelay {
    async fn get_relay(
        &self,
        request: Request<GetRelayRequest>,
    ) -> Result<Response<GetRelayResponse>, Status> {
        if request.into_inner().schema_hash != SCHEMA_HASH {
            return Err(Status::failed_precondition("pamird has another schema"));
        }
        Ok(Response::new(GetRelayResponse {
            release: "fake".to_owned(),
            schema_hash: self.schema_hash.to_vec(),
        }))
    }

    type SyncStream = ReceiverStream<Result<SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        self.streams.hand(request.into_inner()).map(Response::new)
    }
}

/// Dials the worker role's socket as a relay of the schema `schema_hash`, and
/// serves the relay API on the connection. Gives the streams that are opened on
/// it, and the task that serves it, which ends with the connection.
async fn dial(
    path: &Path,
    schema_hash: [u8; 32],
) -> Result<(UnboundedReceiver<Stream>, JoinHandle<()>), Box<dyn Error>> {
    let (streams, handed) = Handoff::new();
    let connection = UnixStream::connect(path).await?;
    let relay = FakeRelay {
        schema_hash,
        streams,
    };
    let serving = spawn(async move {
        let _ = serve(connection, relay).await;
    });
    Ok((handed, serving))
}

/// A line of what the worker role told the relay.
async fn told(stream: &mut Streaming<SyncRequest>) -> Result<String, Box<dyn Error>> {
    let Some(request) = stream.message().await? else {
        return Ok("the stream ended".to_owned());
    };
    Ok(match request.statement {
        Some(sync_request::Statement::Machine(machine)) => format!(
            "machine at generation {}, ports {:?}",
            machine.generation,
            machine
                .published_ports
                .iter()
                .map(|port| port.port)
                .collect::<Vec<_>>()
        ),
        Some(sync_request::Statement::Namespace(namespace)) => format!(
            "namespace {}, resolvers {:?}",
            namespace.namespace, namespace.resolvers
        ),
        Some(sync_request::Statement::Pod(pod)) => format!(
            "pod {}.{} run {}, containers {:?}",
            pod.namespace, pod.name, pod.run_number, pod.containers
        ),
        Some(sync_request::Statement::Complete(_)) => "complete".to_owned(),
        Some(sync_request::Statement::NamespaceRemoved(removed)) => {
            format!("namespace {} removed", removed.namespace)
        }
        Some(sync_request::Statement::PodRemoved(removed)) => {
            format!("pod {}.{} removed", removed.namespace, removed.name)
        }
        None => "nothing".to_owned(),
    })
}

/// A message of the relay's.
fn says(statement: Statement) -> Result<SyncResponse, Status> {
    Ok(SyncResponse {
        statement: Some(statement),
    })
}

fn run_status(run_number: u64, state: State) -> Statement {
    Statement::RunStatus(RunStatus {
        run_number,
        state: Some(state),
    })
}

fn unbound(generation: u64, port: u32, reason: &str) -> Statement {
    Statement::MachineStatus(MachineStatus {
        generation,
        unbound: vec![UnboundPort {
            address: "127.0.0.1".to_owned(),
            port,
            reason: reason.to_owned(),
        }],
    })
}

/// The next thing that the worker role reports to the control role.
async fn report(stream: &mut Streaming<WorkerResponse>) -> Result<String, Box<dyn Error>> {
    let WorkerResponse { statement } = stream.message().await?.ok_or("the stream ended")?;
    Ok(match statement {
        Some(WorkerStatement::PodStatus(status)) => {
            format!("{} relay failure {:?}", status.pod_id, status.relay_failure)
        }
        Some(WorkerStatement::WorkerStatus(status)) => format!(
            "worker at generation {}, ports answered {}, unbound {:?}",
            status.generation,
            status.ports_answered,
            status
                .unbound_ports
                .iter()
                .map(|port| (port.port, port.message.clone()))
                .collect::<Vec<_>>()
        ),
        Some(WorkerStatement::Complete(_)) => "complete".to_owned(),
        other => format!("{other:?}"),
    })
}

/// Waits for `future` without a turn for any other task, for a store's answer,
/// which comes from another thread.
async fn holding_the_loop<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    unconstrained(poll_fn(move |context| {
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(context) {
                return Poll::Ready(output);
            }
            thread::yield_now();
        }
    }))
    .await
}

/// The settings that pamird applies at its start, before anything else.
fn settings() -> WorkerChange {
    WorkerChange::ApplySettings {
        address_range: "10.250.0.0/16".to_owned(),
        uplinks: "default".to_owned(),
        id_range: "2113929216-2130706431".to_owned(),
    }
}

fn namespace_config(generation: u64, resolvers: &[&str]) -> WorkerChange {
    WorkerChange::HoldNamespaceConfig(NamespaceConfig {
        namespace: "shop".to_owned(),
        generation,
        resolvers: resolvers.iter().map(|&resolver| resolver.into()).collect(),
        pod_connection_limit: Some(1024),
        ..NamespaceConfig::default()
    })
}

/// The worker's config at a generation, filled in as the control role sends
/// it, with one published port for each of `ports`.
fn worker_config(generation: u64, ports: &[u32]) -> WorkerChange {
    WorkerChange::HoldWorkerConfig(fill_worker_config(&WorkerConfig {
        generation,
        published_ports: ports
            .iter()
            .map(|&port| PublishedPort {
                address: "127.0.0.1".to_owned(),
                port,
                namespace: "shop".to_owned(),
                to: Some(published_port::To::Registry(NamespaceRegistry {})),
            })
            .collect(),
        ..WorkerConfig::default()
    }))
}

/// A pod asked for, whose first run the worker begins.
fn desired(name: &str) -> WorkerChange {
    desired_at(name, 1)
}

/// A pod asked for at a generation, whose next run the worker begins.
fn desired_at(name: &str, generation: u64) -> WorkerChange {
    WorkerChange::Desire {
        pod: Pod {
            namespace: "shop".to_owned(),
            name: name.to_owned(),
            id: format!("id-{name}"),
            manager: Manager::Tenant.into(),
            generation,
            spec_id: format!("spec-{name}"),
            desired_state: DesiredState::Running.into(),
            created_at: None,
        },
        spec: Some(PodSpec {
            id: format!("spec-{name}"),
            pod_id: format!("id-{name}"),
            runtime: "runsc".to_owned(),
            network: NetworkMode::None.into(),
            restart: RestartPolicy::Never.into(),
            listeners: vec![Listener {
                name: "web".to_owned(),
                form: Some(listener::Form::Path(PathListener {})),
                callers: Vec::new(),
            }],
            containers: vec![Container {
                name: "app".to_owned(),
                image: "sha256:aa".to_owned(),
                ..Container::default()
            }],
            ..PodSpec::default()
        }),
        start: RunStart {
            now: Timestamp::default(),
            netshim_wire_format: 1,
        },
    }
}

/// The relay told of everything it should hold, and then of each change, and
/// what it answers taken. The list names the machine, the namespace, and the
/// run that the records show as running, and not the one that is still
/// starting, which the pod runner tells of once its directories are made. The
/// relay's reason for a run it failed, and a port it could not bind, show in
/// the worker's own statuses, and go when the relay says otherwise, or when the
/// config that the port was of changes. What does not check is dropped, and the
/// stream goes on: a status of a run the relay was not told of, a reason with a
/// line break, a state that is not given, and a port that is not published. So
/// is an answer to another config. The log holds none of the relay's text. A
/// pod or a namespace that is forgotten and there again before the relay is
/// told of either is not said to be removed, and a pod's later run takes the
/// place of the one before it, with its status. A config that a run needs goes
/// ahead of it, though the run was queued first. A run told of twice keeps its
/// status, and one forgotten late leaves the pod's later run alone.
#[tokio::test(flavor = "current_thread")]
async fn keeps_the_relay_in_step() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    // The log from here on, since opening the store names its directory.
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let (role, _steps) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    for change in [
        worker_config(3, &[5000]),
        namespace_config(1, &[]),
        desired("web"),
        WorkerChange::RunRunning {
            run: 1,
            now: role.now(),
        },
        desired("cache"),
    ] {
        role.hand(change).await;
    }
    role.tell_relay_of_running_runs();
    // A unix socket's path holds at most 107 bytes, more than the target
    // directory's path leaves.
    let sockets = tempdir()?;
    let path = sockets.path().join("relay-api.sock");
    let keeping = spawn(role.clone().keep_relay(bind(&path, 0o660, None)?));

    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(pamir_worker_api::serve(worker_end, role.clone()));
    let mut worker = pamir_worker_api::client(pamir_grpc_transport::client(control_end).await?);
    let (_requests, outgoing) = mpsc::channel(16);
    let mut reported = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    while report(&mut reported).await? != "complete" {}

    let (mut handed, _serving) = dial(&path, SCHEMA_HASH).await?;
    let Handed {
        mut incoming,
        outgoing,
    } = handed.recv().await.ok_or("no stream was opened")?;
    let mut seen = String::new();
    for _ in 0..4 {
        writeln!(seen, "the list: {}", told(&mut incoming).await?)?;
    }
    let mut statuses = role.relay_statuses();
    for statement in [
        Statement::Complete(Complete {}),
        run_status(1, State::Applied(Applied {})),
        run_status(1, State::NetshimReady(NetshimReady {})),
        unbound(3, 5000, "the address is in use"),
    ] {
        outgoing.send(says(statement)).await?;
    }
    writeln!(seen, "reported: {}", report(&mut reported).await?)?;
    writeln!(
        seen,
        "held of the runs: {:?}",
        *statuses.borrow_and_update()
    )?;

    role.tell_relay(2);
    writeln!(seen, "a run told of: {}", told(&mut incoming).await?)?;
    for statement in [
        run_status(9, State::Applied(Applied {})),
        run_status(
            1,
            State::Failed(Failed {
                reason: "a line\nbreak".to_owned(),
            }),
        ),
        Statement::RunStatus(RunStatus {
            run_number: 1,
            state: None,
        }),
        unbound(3, 6000, "not published"),
        unbound(2, 5000, "another config"),
        run_status(
            1,
            State::Failed(Failed {
                reason: "netshim sent a header that does not read".to_owned(),
            }),
        ),
    ] {
        outgoing.send(says(statement)).await?;
    }
    writeln!(seen, "reported: {}", report(&mut reported).await?)?;
    outgoing
        .send(says(run_status(1, State::Applied(Applied {}))))
        .await?;
    writeln!(seen, "reported: {}", report(&mut reported).await?)?;

    role.hand(worker_config(4, &[5000, 6000])).await;
    writeln!(seen, "a config: {}", told(&mut incoming).await?)?;
    writeln!(seen, "reported: {}", report(&mut reported).await?)?;
    role.hand(namespace_config(2, &["9.9.9.9"])).await;
    writeln!(seen, "a config: {}", told(&mut incoming).await?)?;
    role.forget_at_relay(
        &PodKey {
            namespace: "shop".to_owned(),
            name: "web".to_owned(),
        },
        1,
    );
    writeln!(seen, "a run forgotten: {}", told(&mut incoming).await?)?;
    writeln!(
        seen,
        "held of the runs: {:?}",
        *statuses.borrow_and_update()
    )?;
    role.hand(WorkerChange::DropNamespaceConfig {
        namespace: "shop".to_owned(),
    })
    .await;
    writeln!(seen, "a config dropped: {}", told(&mut incoming).await?)?;

    role.tell_relay(1);
    writeln!(seen, "told again of a run: {}", told(&mut incoming).await?)?;
    role.forget_at_relay(
        &PodKey {
            namespace: "shop".to_owned(),
            name: "web".to_owned(),
        },
        1,
    );
    role.tell_relay(1);
    writeln!(seen, "forgotten and told: {}", told(&mut incoming).await?)?;
    role.hand(namespace_config(3, &[])).await;
    writeln!(seen, "a config: {}", told(&mut incoming).await?)?;
    // The third change is handed last, and the loop is kept from its other
    // tasks until the store has answered it, and so the two before it. So the
    // worker role acts on both before it sends anything.
    join!(
        biased;
        role.hand(WorkerChange::DropNamespaceConfig {
            namespace: "shop".to_owned(),
        }),
        role.hand(namespace_config(4, &["9.9.9.9"])),
        async { holding_the_loop(role.database().change(worker_config(4, &[5000, 6000]))).await },
    );
    writeln!(
        seen,
        "dropped and there again: {}",
        told(&mut incoming).await?
    )?;

    outgoing
        .send(says(run_status(1, State::Applied(Applied {}))))
        .await?;
    let _ = statuses
        .wait_for(|statuses| statuses.contains_key(&1))
        .await?;
    writeln!(
        seen,
        "held of the runs: {:?}",
        *statuses.borrow_and_update()
    )?;
    role.tell_relay(1);
    writeln!(
        seen,
        "told twice of a run: {}, held {:?}",
        told(&mut incoming).await?,
        *statuses.borrow_and_update()
    )?;
    for change in [
        WorkerChange::EndRun {
            run: 1,
            reason: "exited".to_owned(),
            message: String::new(),
            now: role.now(),
        },
        desired_at("web", 2),
    ] {
        role.hand(change).await;
    }
    role.tell_relay(3);
    // The end of the run before it, said late.
    role.forget_at_relay(
        &PodKey {
            namespace: "shop".to_owned(),
            name: "web".to_owned(),
        },
        1,
    );
    writeln!(seen, "a later run: {}", told(&mut incoming).await?)?;
    writeln!(
        seen,
        "held of the runs: {:?}",
        *statuses.borrow_and_update()
    )?;
    // The run is queued first. The loop is then kept from its other tasks until
    // the config is stored, so the run's message is built from records that
    // hold it.
    role.tell_relay(3);
    join!(
        biased;
        role.hand(namespace_config(5, &["2.2.2.2"])),
        async {
            holding_the_loop(role.database().change(worker_config(4, &[5000, 6000]))).await
        },
    );
    for _ in 0..3 {
        writeln!(
            seen,
            "a run ahead of a config: {}",
            told(&mut incoming).await?
        )?;
    }
    // The same, for a namespace made again under its name at the same
    // generation, which only its id tells from the one before it.
    let again = || {
        WorkerChange::HoldNamespaceConfig(NamespaceConfig {
            namespace: "shop".to_owned(),
            id: "another".to_owned(),
            generation: 5,
            resolvers: vec!["3.3.3.3".to_owned()],
            pod_connection_limit: Some(1024),
            ..NamespaceConfig::default()
        })
    };
    role.tell_relay(3);
    join!(
        biased;
        role.hand(WorkerChange::DropNamespaceConfig {
            namespace: "shop".to_owned(),
        }),
        role.hand(again()),
        async {
            holding_the_loop(role.database().change(worker_config(4, &[5000, 6000]))).await
        },
    );
    for _ in 0..3 {
        writeln!(
            seen,
            "a run ahead of a namespace made again: {}",
            told(&mut incoming).await?
        )?;
    }
    // The config is gone, and is then held again as it was, with a run ahead.
    role.hand(WorkerChange::DropNamespaceConfig {
        namespace: "shop".to_owned(),
    })
    .await;
    writeln!(seen, "a config dropped: {}", told(&mut incoming).await?)?;
    role.tell_relay(3);
    join!(
        biased;
        role.hand(again()),
        async {
            holding_the_loop(role.database().change(worker_config(4, &[5000, 6000]))).await
        },
    );
    for _ in 0..3 {
        writeln!(
            seen,
            "a run ahead of the same config: {}",
            told(&mut incoming).await?
        )?;
    }
    writeln!(seen, "logged:\n{}", logged.text()?)?;
    assert_snapshot!(seen, @r#"
    the list: machine at generation 3, ports [5000]
    the list: namespace shop, resolvers []
    the list: pod shop.web run 1, containers ["app"]
    the list: complete
    reported: worker at generation 3, ports answered true, unbound [(5000, "the address is in use")]
    held of the runs: {1: NetshimReady}
    a run told of: pod shop.cache run 2, containers ["app"]
    reported: id-web relay failure "netshim sent a header that does not read"
    reported: id-web relay failure ""
    a config: machine at generation 4, ports [5000, 6000]
    reported: worker at generation 4, ports answered false, unbound []
    a config: namespace shop, resolvers ["9.9.9.9"]
    a run forgotten: pod shop.web removed
    held of the runs: {}
    a config dropped: namespace shop removed
    told again of a run: pod shop.web run 1, containers ["app"]
    forgotten and told: pod shop.web run 1, containers ["app"]
    a config: namespace shop, resolvers []
    dropped and there again: namespace shop, resolvers ["9.9.9.9"]
    held of the runs: {1: Applied}
    told twice of a run: pod shop.web run 1, containers ["app"], held {1: Applied}
    a later run: pod shop.web run 3, containers ["app"]
    held of the runs: {}
    a run ahead of a config: namespace shop, resolvers ["2.2.2.2"]
    a run ahead of a config: pod shop.web run 3, containers ["app"]
    a run ahead of a config: namespace shop, resolvers ["2.2.2.2"]
    a run ahead of a namespace made again: namespace shop, resolvers ["3.3.3.3"]
    a run ahead of a namespace made again: pod shop.web run 3, containers ["app"]
    a run ahead of a namespace made again: namespace shop, resolvers ["3.3.3.3"]
    a config dropped: namespace shop removed
    a run ahead of the same config: namespace shop, resolvers ["3.3.3.3"]
    a run ahead of the same config: pod shop.web run 3, containers ["app"]
    a run ahead of the same config: namespace shop, resolvers ["3.3.3.3"]
    logged:
     WARN pamir_worker::relay: a message from the relay is dropped: a reason has 1 to 1024 bytes, each printable ASCII held=0
    "#);
    keeping.abort();
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A relay's list counts by what the relay is told of when the list ends, and
/// takes the place of all that was said before. A run forgotten while the list
/// is read has no status after it, and the answer to a config that changed
/// meanwhile is no answer to the next. A list that says nothing of a run clears
/// the run's failure, and one that is cut short changes nothing. An answer that
/// does not check leaves the one before it in place. tokio's clock is paused,
/// and moved by the test.
#[tokio::test(flavor = "current_thread")]
async fn takes_a_list_as_of_its_end() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let (role, _steps) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    for change in [
        worker_config(3, &[5000]),
        namespace_config(1, &[]),
        desired("web"),
        desired("cache"),
    ] {
        role.hand(change).await;
    }
    role.tell_relay(1);
    role.tell_relay(2);
    pause();
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(pamir_worker_api::serve(worker_end, role.clone()));
    let mut worker = pamir_worker_api::client(pamir_grpc_transport::client(control_end).await?);
    let (_requests, outgoing) = mpsc::channel(16);
    let mut reported = worker
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    while report(&mut reported).await? != "complete" {}
    let sockets = tempdir()?;
    let path = sockets.path().join("relay-api.sock");
    let keeping = spawn(role.clone().keep_relay(bind(&path, 0o660, None)?));
    let (mut handed, _serving) = dial(&path, SCHEMA_HASH).await?;
    let mut seen = String::new();
    let statuses = role.relay_statuses();
    let failed = |run: u64, reason: &str| {
        run_status(
            run,
            State::Failed(Failed {
                reason: reason.to_owned(),
            }),
        )
    };
    // A message that does not check is logged once it is read, and so are the
    // messages ahead of it.
    let nothing = || Ok(SyncResponse { statement: None });
    let read = async |lines: usize| -> Result<(), Box<dyn Error>> {
        while logged
            .text()?
            .matches("a message from the relay is dropped")
            .count()
            < lines
        {
            yield_now().await;
        }
        Ok(())
    };

    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    for statement in [
        failed(1, "of web"),
        failed(2, "of cache"),
        unbound(3, 5000, "the address is in use"),
        unbound(3, 6000, "not published"),
    ] {
        outgoing.send(says(statement)).await?;
    }
    read(1).await?;
    role.forget_at_relay(
        &PodKey {
            namespace: "shop".to_owned(),
            name: "web".to_owned(),
        },
        1,
    );
    outgoing
        .send(says(Statement::Complete(Complete {})))
        .await?;
    for _ in 0..2 {
        writeln!(seen, "the first list: {}", report(&mut reported).await?)?;
    }
    writeln!(seen, "held of the runs: {:?}", *statuses.borrow())?;
    drop(outgoing);
    writeln!(seen, "its stream ended: {}", report(&mut reported).await?)?;

    let (mut handed, serving) = dial(&path, SCHEMA_HASH).await?;
    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    outgoing
        .send(says(run_status(2, State::Applied(Applied {}))))
        .await?;
    drop(outgoing);
    serving.await?;
    writeln!(
        seen,
        "a list cut short, held of the runs: {:?}",
        *statuses.borrow()
    )?;

    let (mut handed, _serving) = dial(&path, SCHEMA_HASH).await?;
    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    outgoing
        .send(says(Statement::Complete(Complete {})))
        .await?;
    writeln!(seen, "an empty list: {}", report(&mut reported).await?)?;
    writeln!(seen, "held of the runs: {:?}", *statuses.borrow())?;
    drop(outgoing);

    let (mut handed, _serving) = dial(&path, SCHEMA_HASH).await?;
    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    // A line a minute is logged of what does not check.
    advance(Duration::from_secs(61)).await;
    outgoing
        .send(says(unbound(3, 5000, "the address is in use")))
        .await?;
    outgoing.send(nothing()).await?;
    read(2).await?;
    without_idling(role.hand(worker_config(4, &[6000]))).await;
    writeln!(seen, "a config: {}", report(&mut reported).await?)?;
    outgoing
        .send(says(Statement::Complete(Complete {})))
        .await?;
    outgoing.send(says(failed(2, "again"))).await?;
    for _ in 0..2 {
        writeln!(seen, "after the list: {}", report(&mut reported).await?)?;
    }
    // One that says nothing is logged after the list too.
    advance(Duration::from_secs(61)).await;
    outgoing.send(nothing()).await?;
    read(3).await?;
    writeln!(seen, "logged:\n{}", logged.text()?)?;
    assert_snapshot!(seen, @r#"
    the first list: id-cache relay failure "of cache"
    the first list: worker at generation 3, ports answered true, unbound [(5000, "the address is in use")]
    held of the runs: {2: Failed(Reason("of cache"))}
    its stream ended: worker at generation 3, ports answered false, unbound []
    a list cut short, held of the runs: {2: Failed(Reason("of cache"))}
    an empty list: id-cache relay failure ""
    held of the runs: {}
    a config: worker at generation 4, ports answered false, unbound []
    after the list: worker at generation 4, ports answered false, unbound []
    after the list: id-cache relay failure "again"
    logged:
     WARN pamir_worker::relay: a message from the relay is dropped: `unbound` names a port that the machine does not publish held=0
     WARN pamir_worker::relay: the sync stream with the relay ended held=0
     WARN pamir_worker::relay: the sync stream with the relay ended: the relay's statuses were cut short held=0
     WARN pamir_worker::relay: a message from the relay is dropped: `statement` is not given held=0
     WARN pamir_worker::relay: a message from the relay is dropped: `statement` is not given held=0
    "#);
    keeping.abort();
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The relay's answer about the published ports goes with its connection: once
/// the connection ends, as it does with its stream, and once another takes its
/// place, here that of a relay with another schema, which never answers.
#[tokio::test(flavor = "current_thread")]
async fn forgets_the_answer_of_a_relay_that_is_gone() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    let (role, _steps) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    role.hand(worker_config(3, &[5000])).await;
    let sockets = tempdir()?;
    let path = sockets.path().join("relay-api.sock");
    let keeping = spawn(role.clone().keep_relay(bind(&path, 0o660, None)?));
    // A stream to a control role opens with the worker's status.
    let reporting = async || -> Result<_, Box<dyn Error>> {
        let (control_end, worker_end) = duplex(64 * 1024);
        spawn(pamir_worker_api::serve(worker_end, role.clone()));
        let mut worker = pamir_worker_api::client(pamir_grpc_transport::client(control_end).await?);
        let (requests, outgoing) = mpsc::channel(16);
        let reported = worker
            .sync(ReceiverStream::new(outgoing))
            .await?
            .into_inner();
        // The connection closes with the client.
        Ok(((worker, requests), reported))
    };
    let mut seen = String::new();
    let (_control, mut reported) = reporting().await?;
    writeln!(seen, "no relay: {}", report(&mut reported).await?)?;
    while report(&mut reported).await? != "complete" {}
    let answer = || {
        [
            Statement::MachineStatus(MachineStatus {
                generation: 3,
                unbound: Vec::new(),
            }),
            Statement::Complete(Complete {}),
        ]
    };

    let (mut handed, relay) = dial(&path, SCHEMA_HASH).await?;
    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    for statement in answer() {
        outgoing.send(says(statement)).await?;
    }
    writeln!(seen, "it answered: {}", report(&mut reported).await?)?;
    drop(outgoing);
    relay.await?;
    writeln!(
        seen,
        "its connection ended: {}",
        report(&mut reported).await?
    )?;

    let (mut handed, _serving) = dial(&path, SCHEMA_HASH).await?;
    let Handed { outgoing, .. } = handed.recv().await.ok_or("no stream was opened")?;
    for statement in answer() {
        outgoing.send(says(statement)).await?;
    }
    writeln!(seen, "another answered: {}", report(&mut reported).await?)?;
    let _other = dial(&path, [7; 32]).await?;
    writeln!(
        seen,
        "one of another schema took its place: {}",
        report(&mut reported).await?
    )?;
    assert_snapshot!(seen, @"
    no relay: worker at generation 3, ports answered false, unbound []
    it answered: worker at generation 3, ports answered true, unbound []
    its connection ended: worker at generation 3, ports answered false, unbound []
    another answered: worker at generation 3, ports answered true, unbound []
    one of another schema took its place: worker at generation 3, ports answered false, unbound []
    ");
    keeping.abort();
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A connection ends with its stream, and the relay is told everything again
/// on the next one it makes. The relay's list then takes the place of all it
/// said before: a run that it does not name has no status, and no failure. A
/// second connection takes the place of the first. A relay built with another
/// schema is told nothing, and its connection is kept, so that it does not dial
/// for nothing. A relay that leaves too much unread has its connection ended.
/// The log says that a stream failed, and none of the relay's words for it.
/// tokio's clock is paused, so an hour takes no time.
#[tokio::test(flavor = "current_thread")]
async fn says_everything_again_on_each_connection() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    database.change(settings()).await;
    // The log from here on, since opening the store names its directory.
    let logged = Logged::default();
    let _subscriber = set_default(logged.subscriber());
    let (role, _steps) = WorkerRole::new(
        &threads,
        database,
        Facts::default(),
        Clock::new(UNIX_EPOCH),
        directory.path().join("logs"),
    )?;
    for change in [namespace_config(1, &[]), desired("web"), desired("cache")] {
        role.hand(change).await;
    }
    role.tell_relay(1);
    role.tell_relay(2);
    pause();
    let sockets = tempdir()?;
    let path = sockets.path().join("relay-api.sock");
    let keeping = spawn(role.clone().keep_relay(bind(&path, 0o660, None)?));
    let mut seen = String::new();
    let mut statuses = role.relay_statuses();

    let (mut handed, first) = dial(&path, SCHEMA_HASH).await?;
    let Handed {
        mut incoming,
        outgoing,
    } = handed.recv().await.ok_or("no stream was opened")?;
    while told(&mut incoming).await? != "complete" {}
    for statement in [
        run_status(1, State::Applied(Applied {})),
        run_status(
            2,
            State::Failed(Failed {
                reason: "no directory".to_owned(),
            }),
        ),
        Statement::Complete(Complete {}),
    ] {
        outgoing.send(says(statement)).await?;
    }
    statuses.changed().await?;
    writeln!(seen, "the first list: {:?}", *statuses.borrow_and_update())?;
    outgoing
        .send(Err(Status::internal("a line\nof the relay's own")))
        .await?;
    first.await?;
    let (mut handed, first) = dial(&path, SCHEMA_HASH).await?;
    let Handed {
        mut incoming,
        outgoing,
    } = handed.recv().await.ok_or("no stream was opened")?;
    writeln!(seen, "its connection ended, and on the next:")?;
    for _ in 0..5 {
        writeln!(seen, "  {}", told(&mut incoming).await?)?;
    }
    writeln!(seen, "meanwhile: {:?}", *statuses.borrow_and_update())?;
    for statement in [
        run_status(1, State::NetshimReady(NetshimReady {})),
        Statement::Complete(Complete {}),
    ] {
        outgoing.send(says(statement)).await?;
    }
    statuses.changed().await?;
    writeln!(seen, "its list: {:?}", *statuses.borrow_and_update())?;

    let (mut later, connection) = dial(&path, SCHEMA_HASH).await?;
    let mut unread = later.recv().await.ok_or("no stream was opened")?;
    writeln!(
        seen,
        "another connection, and the one before it ended: {}",
        first.await.is_ok()
    )?;
    while told(&mut unread.incoming).await? != "complete" {}
    // Nothing is sent meanwhile, since the loop runs no other task.
    for _ in 0..=MOST_CHANGES {
        role.forget_at_relay(
            &PodKey {
                namespace: "shop".to_owned(),
                name: "web".to_owned(),
            },
            1,
        );
        role.tell_relay(1);
    }
    connection.await?;
    writeln!(seen, "too much unread, and the connection ended")?;

    let (mut other, serving) = dial(&path, [7; 32]).await?;
    while !logged.text()?.contains("another schema") {
        yield_now().await;
    }
    let opened = select! {
        biased;
        stream = other.recv() => stream.is_some(),
        () = tokio::time::sleep(Duration::from_secs(3600)) => false,
    };
    writeln!(
        seen,
        "a relay of another schema, in an hour: a stream {opened}, its connection ended {}",
        serving.is_finished()
    )?;
    writeln!(seen, "logged:\n{}", logged.text()?)?;
    assert_snapshot!(seen, @r#"
    the first list: {1: Applied, 2: Failed(Reason("no directory"))}
    its connection ended, and on the next:
      machine at generation 0, ports []
      namespace shop, resolvers []
      pod shop.cache run 2, containers ["app"]
      pod shop.web run 1, containers ["app"]
      complete
    meanwhile: {1: Applied, 2: Failed(Reason("no directory"))}
    its list: {1: NetshimReady}
    another connection, and the one before it ended: true
    too much unread, and the connection ended
    a relay of another schema, in an hour: a stream false, its connection ended false
    logged:
     WARN pamir_worker::relay: the sync stream with the relay ended: the relay API failed: Internal error held=0
     WARN pamir_worker::relay: the sync stream with the relay ended: the far end left more than 10000 changes unread held=0
     WARN pamir_worker::relay: the relay was built with another schema of the relay API than this pamird, and is told nothing until `pamir install` restarts it held=0
    "#);
    keeping.abort();
    drop(role);
    threads.finish().await;
    Ok(())
}
