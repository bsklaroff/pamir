//! Integration tests of `pamir-control`: the files it keeps beside its
//! records, and the control role syncing with a worker that the test fakes from
//! the service the worker API's schema generates.

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    os::unix::fs::MetadataExt,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::pin,
    sync::{Mutex, PoisonError},
    time::{Duration, UNIX_EPOCH},
};

use insta::assert_snapshot;
use pamir_control::{
    files::{Places, Store, registry_machine_file},
    role::{ControlRole, SyncError},
};
use pamir_database::{Database, Outcome, Settings, TestDisk};
use pamir_records::{
    control::{
        Configuration, Control, ControlChange, ControlEffect, Removal, Start,
        schema::{Namespace, RegistryKey, RegistryLimits, TenantLimits},
    },
    shared::{
        PodKey,
        schema::{
            Container, DesiredState, Manager, NamespaceConfig, NamespaceStatus, NetworkMode,
            PodRun, PodRunContainer, PodRunState, PodSpec, PodStatus, RestartPolicy, WorkerConfig,
        },
    },
};
use pamir_service_lifecycle::{Clock, TestThreads};
use pamir_worker_api::{
    REVISION, client,
    schema::{
        Complete, GetWorkerRequest, GetWorkerResponse, ListPodRunsRequest, ListPodRunsResponse,
        PodGone, SyncRequest, SyncResponse, sync_request, sync_response,
        worker_service_server::WorkerService,
    },
    serve,
};
use prost_types::{Duration as ProtoDuration, Timestamp};
use rustix::process::{getgid, getuid};
use tempfile::tempdir_in;
use tokio::{
    io::duplex,
    select, spawn,
    sync::{mpsc, oneshot},
    task::yield_now,
    time::{advance, pause, sleep},
};
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tonic::{Request, Response, Status, Streaming};

fn namespace(name: &str) -> Namespace {
    Namespace {
        namespace_config: Some(NamespaceConfig {
            namespace: name.to_owned(),
            ended_run_retention: Some(ProtoDuration {
                seconds: 30,
                nanos: 0,
            }),
            ..NamespaceConfig::default()
        }),
        tenant_limits: Some(TenantLimits {
            runtimes: vec!["runsc".to_owned()],
            network_modes: vec![NetworkMode::None.into()],
            ..TenantLimits::default()
        }),
        ..Namespace::default()
    }
}

fn spec(restart: RestartPolicy, auto_remove: bool) -> PodSpec {
    PodSpec {
        runtime: "runsc".to_owned(),
        restart: restart.into(),
        auto_remove,
        containers: vec![Container {
            name: "app".to_owned(),
            image: format!("sha256:{}", "a".repeat(64)),
            ..Container::default()
        }],
        ..PodSpec::default()
    }
}

fn key(name: &str) -> PodKey {
    PodKey {
        namespace: "shop".to_owned(),
        name: name.to_owned(),
    }
}

/// A start with fixed ids, as the loop would make them.
fn start(name: &str, id: &str, spec: PodSpec) -> ControlChange {
    ControlChange::Start(Start {
        key: key(name),
        manager: Manager::Tenant,
        spec,
        pod_id: id.to_owned(),
        spec_id: format!("{id}-spec"),
        now: Timestamp::default(),
    })
}

fn status(pod_id: &str, generation: u64, run: PodRunState, ended_at: Option<i64>) -> PodStatus {
    PodStatus {
        pod_id: pod_id.to_owned(),
        generation,
        desired_state: DesiredState::Running.into(),
        spec_id: format!("{pod_id}-spec"),
        run: Some(PodRun {
            number: 1,
            pod_id: pod_id.to_owned(),
            generation,
            spec_id: format!("{pod_id}-spec"),
            state: run.into(),
            ended_at: ended_at.map(|seconds| Timestamp { seconds, nanos: 0 }),
            ..PodRun::default()
        }),
        ..PodStatus::default()
    }
}

/// A line of what the control role sent the worker.
fn line(request: &SyncRequest) -> String {
    match &request.statement {
        Some(sync_request::Statement::WorkerConfig(config)) => {
            format!("worker config at generation {}", config.generation)
        }
        Some(sync_request::Statement::NamespaceConfig(config)) => format!(
            "namespace {} at generation {}",
            config.namespace, config.generation
        ),
        Some(sync_request::Statement::DesiredPod(desired)) => {
            let pod = desired.pod.clone().unwrap_or_default();
            format!(
                "pod {} {} at generation {} {:?}, with a spec: {}",
                pod.name,
                pod.id,
                pod.generation,
                pod.desired_state(),
                desired.spec.is_some()
            )
        }
        Some(sync_request::Statement::Complete(_)) => "complete".to_owned(),
        Some(sync_request::Statement::NamespaceRemoved(removed)) => {
            format!("namespace {} removed", removed.namespace)
        }
        Some(sync_request::Statement::PodRemoved(removed)) => {
            format!("pod {} removed", removed.pod_id)
        }
        None => "nothing".to_owned(),
    }
}

/// A worker faked from the generated service: it lists what the test gives it,
/// passes on what the control role sends, and says what the test hands it
/// later, while the stream lasts. Statuses cut short have no `Complete`, and
/// the stream ends after them.
struct FakeWorker {
    /// The revision of the worker API that the fake speaks.
    revision: u32,
    statuses: Vec<sync_response::Statement>,
    cut: bool,
    sent: mpsc::UnboundedSender<SyncRequest>,
    /// What the fake says after its statuses, as the test hands it, or the
    /// error that ends its stream.
    later: Mutex<Option<mpsc::UnboundedReceiver<Result<SyncResponse, Status>>>>,
    /// Where the fake reads what it is sent only once the test says, what the
    /// test says it by.
    reads: Mutex<Option<oneshot::Receiver<()>>>,
}

#[tonic::async_trait]
impl WorkerService for FakeWorker {
    async fn get_worker(
        &self,
        _request: Request<GetWorkerRequest>,
    ) -> Result<Response<GetWorkerResponse>, Status> {
        Ok(Response::new(GetWorkerResponse {
            release: "fake".to_owned(),
            revision: self.revision,
            content_directory: "/var/lib/containerd/content".to_owned(),
            snapshots_directory: "/var/lib/containerd/snapshots".to_owned(),
            ..GetWorkerResponse::default()
        }))
    }

    type SyncStream = UnboundedReceiverStream<Result<SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        let mut incoming = request.into_inner();
        let sent = self.sent.clone();
        let (responses, stream) = mpsc::unbounded_channel();
        let end = (!self.cut).then_some(sync_response::Statement::Complete(Complete {}));
        for statement in self.statuses.iter().cloned().chain(end) {
            let _ = responses.send(Ok(SyncResponse {
                statement: Some(statement),
            }));
        }
        if self.cut {
            return Ok(Response::new(UnboundedReceiverStream::new(stream)));
        }
        let later = self
            .later
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut later) = later {
            let responses = responses.clone();
            spawn(async move {
                while let Some(response) = later.recv().await {
                    if responses.send(response).is_err() {
                        return;
                    }
                }
            });
        }
        let reads = self
            .reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        spawn(async move {
            // The stream lasts while the control role's does.
            let _responses = responses;
            if let Some(reads) = reads {
                let _ = reads.await;
            }
            while let Ok(Some(request)) = incoming.message().await {
                if sent.send(request).is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(UnboundedReceiverStream::new(stream)))
    }

    type ListPodRunsStream = ReceiverStream<Result<ListPodRunsResponse, Status>>;

    async fn list_pod_runs(
        &self,
        _request: Request<ListPodRunsRequest>,
    ) -> Result<Response<Self::ListPodRunsStream>, Status> {
        Err(Status::unimplemented("not faked"))
    }
}

/// The names in the directory at `path`, in order.
fn listed(path: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut names: Vec<String> = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    names.sort();
    Ok(names)
}

/// Enough turns of the loop for every task to act on what is ready, and on
/// each timer that is due. tokio looks at its timers only every 61 turns while
/// the runtime does not idle.
async fn turns() {
    for _ in 0..200 {
        yield_now().await;
    }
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

/// The registry's files and the namespaces' socket directories, from the
/// config: a namespace's keys and limits, the store's reserve with where the
/// worker says containerd keeps its store, and the directory of a namespace
/// the config no longer holds removed. A namespace's directory is made with
/// its mode, or given it where it has another. A config in which a caller set
/// a namespace's id is refused, and leaves no file.
#[tokio::test(flavor = "current_thread")]
async fn keeps_the_registry_files() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let mut seen = String::new();
    let mut shop = namespace("shop");
    shop.registry_keys = vec![RegistryKey {
        id: "key-1".to_owned(),
        public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
    }];
    shop.registry_limits = Some(RegistryLimits {
        push_bytes: Some(1 << 30),
        ..RegistryLimits::default()
    });
    writeln!(
        seen,
        "{}",
        String::from_utf8(
            registry_machine_file(
                5_000_000_000,
                &Store {
                    content_directory: "/var/lib/containerd/content".to_owned(),
                    snapshots_directory: "/var/lib/containerd/snapshots".to_owned(),
                }
            )?
            .write()?
        )?
    )?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(places.namespaces.join("gone"))?;
    fs::create_dir(places.namespaces.join("shop"))?;
    fs::write(places.namespaces.join("gone").join("api.sock"), "")?;
    fs::write(places.registry.join("namespace.gone.json"), "{}")?;
    let role = ControlRole::new(
        database,
        Clock::new(UNIX_EPOCH),
        places.clone(),
        "test".to_owned(),
    );
    role.configure(Configuration {
        namespaces: vec![shop, namespace("edge")],
        ..Configuration::default()
    })
    .await?;
    writeln!(
        seen,
        "{}",
        fs::read_to_string(places.registry.join("namespace.shop.json"))?
    )?;
    writeln!(seen, "registry: {:?}", listed(&places.registry)?)?;
    writeln!(seen, "namespaces: {:?}", listed(&places.namespaces)?)?;
    for name in ["edge", "shop"] {
        let mode = fs::metadata(places.namespaces.join(name))?
            .permissions()
            .mode()
            & 0o7777;
        writeln!(seen, "{name}: {mode:o}")?;
    }
    let mut identified = namespace("identified");
    if let Some(config) = &mut identified.namespace_config {
        config.id = "an id".to_owned();
    }
    if let Outcome::Refused(refusal) = role
        .configure(Configuration {
            namespaces: vec![identified],
            ..Configuration::default()
        })
        .await?
    {
        writeln!(seen, "an id a caller set: {refusal}")?;
    }
    role.configure(Configuration {
        removed_namespaces: vec!["edge".to_owned()],
        ..Configuration::default()
    })
    .await?;
    writeln!(
        seen,
        "after edge is removed: registry {:?}",
        listed(&places.registry)?
    )?;
    writeln!(
        seen,
        "after edge is removed: namespaces {:?}",
        listed(&places.namespaces)?
    )?;
    assert_snapshot!(seen, @r#"
    {
      "version": 1,
      "reserve_bytes": 5000000000,
      "content_directory": "/var/lib/containerd/content",
      "snapshots_directory": "/var/lib/containerd/snapshots"
    }

    {
      "version": 1,
      "namespace": "shop",
      "keys": [
        {
          "id": "key-1",
          "key": "-----BEGIN PUBLIC KEY-----"
        }
      ],
      "limits": {
        "push_bytes": 1073741824,
        "repository_bytes": null,
        "namespace_bytes": null
      }
    }

    registry: ["namespace.edge.json", "namespace.shop.json"]
    namespaces: ["edge", "shop"]
    edge: 2751
    shop: 2751
    an id a caller set: `namespace_config.id` is set by Pamir
    after edge is removed: registry ["namespace.shop.json"]
    after edge is removed: namespaces ["shop"]
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// One namespace's registry file that cannot be written stops no other: a
/// directory stands where `alpha`'s file goes, and `web`'s file is still
/// written, and the file of `zoo`, which the config no longer holds, still
/// removed.
#[tokio::test(flavor = "current_thread")]
async fn writes_every_registry_file_it_can() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(places.registry.join("namespace.alpha.json"))?;
    fs::create_dir_all(&places.namespaces)?;
    fs::write(places.registry.join("namespace.zoo.json"), "{}")?;
    let role = ControlRole::new(
        database,
        Clock::new(UNIX_EPOCH),
        places.clone(),
        "test".to_owned(),
    );
    role.configure(Configuration {
        namespaces: vec![namespace("alpha"), namespace("web")],
        ..Configuration::default()
    })
    .await?;
    let mut seen = String::new();
    writeln!(seen, "registry: {:?}", listed(&places.registry)?)?;
    writeln!(
        seen,
        "alpha's is a directory: {}",
        places.registry.join("namespace.alpha.json").is_dir()
    )?;
    let web = fs::metadata(places.registry.join("namespace.web.json"))?;
    writeln!(seen, "web's has the mode {:o}", web.mode() & 0o7777)?;
    assert_snapshot!(seen, @r#"
    registry: ["namespace.alpha.json", "namespace.web.json"]
    alpha's is a directory: true
    web's has the mode 600
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A write of the control role's files that fails is tried again: a
/// directory stands where a namespace's registry file goes when the namespace
/// is made, so its file is not written, and once the directory is gone, the
/// file is there after the first wait, of a second. A directory in the way
/// fails the write for root too, where a read-only directory would not.
#[tokio::test(flavor = "current_thread")]
async fn writes_its_files_again_after_a_failure() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    pause();
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let file = places.registry.join("namespace.shop.json");
    fs::create_dir_all(&file)?;
    let role = ControlRole::new(
        database,
        Clock::new(UNIX_EPOCH),
        places.clone(),
        "test".to_owned(),
    );
    let keeping = spawn(role.clone().keep_files());
    without_idling(role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    }))
    .await?;
    let mut seen = String::new();
    writeln!(seen, "a directory in the way, written: {}", file.is_file())?;
    fs::remove_dir(&file)?;
    // tokio's paused clock moves from one timer to the next while the test
    // sleeps, so the files are written again before a wait that ends after
    // theirs.
    sleep(Duration::from_millis(990)).await;
    writeln!(seen, "just before a second, written: {}", file.is_file())?;
    sleep(Duration::from_millis(20)).await;
    writeln!(seen, "just after, written: {}", file.is_file())?;
    assert_snapshot!(seen, @"
    a directory in the way, written: false
    just before a second, written: false
    just after, written: true
    ");
    keeping.abort();
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The control role syncs with a faked worker: it takes the worker's statuses,
/// applies the one rule for what the worker lost, and tells it everything it
/// should hold, for a pod the worker has, one it lacks and never reported, one
/// it lost, one it has under an id the control role does not know, and one it
/// has at a generation ahead of the control role's. Statuses cut short, with no
/// `Complete`, end the sync stream before any of them is taken, so no pod is
/// removed as lost. Each change after goes down the open stream. When the
/// stream ends, the resync that follows brings the worker into step again.
#[tokio::test(flavor = "current_thread")]
async fn syncs_with_a_worker() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        worker_config: Some(WorkerConfig::default()),
        ..Configuration::default()
    })
    .await?;
    for change in [
        start("has", "id-1", spec(RestartPolicy::Always, false)),
        start("never-reported", "id-2", spec(RestartPolicy::Never, false)),
        start("lost", "id-3", spec(RestartPolicy::Never, false)),
        start("ahead", "id-4", spec(RestartPolicy::Always, false)),
        ControlChange::TakePodStatus(status("id-1", 1, PodRunState::Running, None)),
        ControlChange::TakePodStatus(status("id-3", 1, PodRunState::Running, None)),
    ] {
        role.hand(change).await;
    }
    let mut seen = String::new();
    let (sent, mut received) = mpsc::unbounded_channel();
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(
        worker_end,
        FakeWorker {
            revision: REVISION,
            statuses: vec![sync_response::Statement::PodStatus(status(
                "id-1",
                1,
                PodRunState::Running,
                None,
            ))],
            cut: true,
            sent: sent.clone(),
            later: Mutex::new(None),
            reads: Mutex::new(None),
        },
    ));
    let cut = match role.sync(client(control_end).await?).await {
        Ok(()) => "met".to_owned(),
        Err(error) => error.to_string(),
    };
    let held: Vec<String> = role
        .database()
        .snapshot()
        .state()
        .pods()
        .values()
        .map(|pod| pod.name.clone())
        .collect();
    writeln!(seen, "statuses cut short: {cut}, pods kept: {held:?}")?;
    let fake = FakeWorker {
        revision: REVISION,
        statuses: vec![
            sync_response::Statement::PodStatus(status("id-1", 1, PodRunState::Running, None)),
            sync_response::Statement::PodStatus(status("stale", 1, PodRunState::Running, None)),
            sync_response::Statement::PodStatus(status("id-4", 5, PodRunState::Running, None)),
        ],
        sent: sent.clone(),
        cut: false,
        later: Mutex::new(None),
        reads: Mutex::new(None),
    };
    let (control_end, worker_end) = duplex(64 * 1024);
    let server = spawn(serve(worker_end, fake));
    let syncing = spawn({
        let role = role.clone();
        async move {
            let worker = client(control_end)
                .await
                .map_err(|error| error.to_string())?;
            role.sync(worker).await.map_err(|error| error.to_string())
        }
    });
    writeln!(seen, "first sync stream, sent:")?;
    loop {
        let Some(request) = received.recv().await else {
            break;
        };
        let line = line(&request);
        writeln!(seen, "  {line}")?;
        if line == "complete" {
            break;
        }
    }
    writeln!(seen, "in step: {}", role.in_step())?;
    role.hand(ControlChange::Stop { key: key("has") }).await;
    writeln!(
        seen,
        "a stop, sent: {}",
        line(&received.recv().await.unwrap_or_default())
    )?;
    server.abort();
    let ended = syncing.await?;
    writeln!(
        seen,
        "the stream ended, with an error: {}, in step: {}",
        ended.is_err(),
        role.in_step()
    )?;
    for pod in role.database().snapshot().state().pods().values() {
        let snapshot = role.database().snapshot();
        let status = snapshot.state().status(&pod.id);
        writeln!(
            seen,
            "{} {} at generation {} {:?}, status at generation {:?}",
            pod.name,
            pod.id,
            pod.generation,
            pod.desired_state(),
            status.map(|status| status.generation)
        )?;
    }
    role.hand(ControlChange::Remove {
        key: key("has"),
        by: Removal::Caller,
    })
    .await;
    let (control_end, worker_end) = duplex(64 * 1024);
    let fake = FakeWorker {
        revision: REVISION,
        statuses: Vec::new(),
        sent,
        cut: false,
        later: Mutex::new(None),
        reads: Mutex::new(None),
    };
    spawn(serve(worker_end, fake));
    let syncing = spawn({
        let role = role.clone();
        async move {
            let worker = client(control_end)
                .await
                .map_err(|error| error.to_string())?;
            role.sync(worker).await.map_err(|error| error.to_string())
        }
    });
    writeln!(
        seen,
        "second sync stream, to a worker that lists nothing, sent:"
    )?;
    loop {
        let Some(request) = received.recv().await else {
            break;
        };
        let line = line(&request);
        writeln!(seen, "  {line}")?;
        if line == "complete" {
            break;
        }
    }
    // A removal asked while no stream was open, though the statuses do not name
    // the pod.
    writeln!(
        seen,
        "  {}",
        line(&received.recv().await.unwrap_or_default())
    )?;
    syncing.abort();
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(
        worker_end,
        FakeWorker {
            revision: REVISION + 1,
            statuses: Vec::new(),
            cut: false,
            sent: mpsc::unbounded_channel().0,
            later: Mutex::new(None),
            reads: Mutex::new(None),
        },
    ));
    let other = match role.sync(client(control_end).await?).await {
        Err(SyncError::Revision { worker }) => format!("refused, at {worker}"),
        Ok(()) => "met".to_owned(),
        Err(error) => error.to_string(),
    };
    writeln!(seen, "a worker of the next revision: {other}")?;
    assert_snapshot!(seen, @r#"
    statuses cut short: the worker's statuses were cut short, pods kept: ["ahead", "has", "lost", "never-reported"]
    first sync stream, sent:
      worker config at generation 1
      namespace shop at generation 1
      pod ahead id-4 at generation 6 Running, with a spec: false
      pod has id-1 at generation 1 Running, with a spec: false
      pod never-reported id-2 at generation 1 Running, with a spec: true
      complete
    in step: true
    a stop, sent: pod has id-1 at generation 1 Stopped, with a spec: false
    the stream ended, with an error: true, in step: false
    ahead id-4 at generation 6 Running, status at generation Some(5)
    has id-1 at generation 1 Stopped, status at generation Some(1)
    never-reported id-2 at generation 1 Running, status at generation None
    second sync stream, to a worker that lists nothing, sent:
      worker config at generation 1
      namespace shop at generation 1
      pod ahead id-4 at generation 6 Running, with a spec: true
      pod never-reported id-2 at generation 1 Running, with a spec: true
      complete
      pod id-1 removed
    a worker of the next revision: refused, at 2
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A pod whose spec asks for removal at its end is removed when its worker
/// reports the end: the worker is told to remove it, and once the worker says
/// that it is gone, watchers hear so with the run's exit statuses. The worker's
/// stream fails just after that word, and the word is still acted on, though
/// the sync stream ends: each change handed before a stream ends is on disk,
/// and is acted on. The records hold no worker config, and the list says the
/// default one all the same, so a worker keeps no other.
#[tokio::test(flavor = "current_thread")]
async fn removes_a_pod_at_its_end() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    })
    .await?;
    for change in [
        start("job", "id-1", spec(RestartPolicy::Never, true)),
        ControlChange::TakePodStatus(status("id-1", 1, PodRunState::Running, None)),
    ] {
        role.hand(change).await;
    }
    let (sent, mut received) = mpsc::unbounded_channel();
    let (later, taken) = mpsc::unbounded_channel();
    let fake = FakeWorker {
        revision: REVISION,
        statuses: vec![sync_response::Statement::PodStatus(status(
            "id-1",
            1,
            PodRunState::Running,
            None,
        ))],
        sent,
        cut: false,
        later: Mutex::new(Some(taken)),
        reads: Mutex::new(None),
    };
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, fake));
    let syncing = spawn({
        let role = role.clone();
        async move {
            let worker = client(control_end)
                .await
                .map_err(|error| error.to_string())?;
            role.sync(worker).await.map_err(|error| error.to_string())
        }
    });
    role.wait_in_step(true).await;
    let mut listed = Vec::new();
    loop {
        let line = line(&received.recv().await.ok_or("the stream ended")?);
        listed.push(line.clone());
        if line == "complete" {
            break;
        }
    }
    let mut events = role.watch();
    let mut ended = status("id-1", 1, PodRunState::Ended, Some(100));
    if let Some(run) = &mut ended.run {
        run.end_reason = "exited".to_owned();
        run.containers = vec![PodRunContainer {
            name: "app".to_owned(),
            exit_status: Some(3),
            ..PodRunContainer::default()
        }];
    }
    later.send(Ok(SyncResponse {
        statement: Some(sync_response::Statement::PodStatus(ended)),
    }))?;
    let told = line(&received.recv().await.unwrap_or_default());
    later.send(Ok(SyncResponse {
        statement: Some(sync_response::Statement::PodGone(PodGone {
            pod_id: "id-1".to_owned(),
        })),
    }))?;
    later.send(Err(Status::unavailable(
        "the worker could not store a change",
    )))?;
    let mut seen = String::new();
    writeln!(seen, "the list: {}", listed.join(", "))?;
    writeln!(seen, "then: {told}")?;
    loop {
        if let ControlEffect::PodRemoved { pod_id, status, .. } = events.recv().await? {
            let run = status.and_then(|status| status.run).unwrap_or_default();
            writeln!(
                seen,
                "removed {pod_id}, which ended {:?}: {:?}",
                run.end_reason,
                run.containers
                    .iter()
                    .map(|container| (container.name.clone(), container.exit_status))
                    .collect::<Vec<_>>()
            )?;
            break;
        }
    }
    writeln!(seen, "the sync stream: {:?}", syncing.await?)?;
    writeln!(
        seen,
        "pods left: {}",
        role.database().snapshot().state().pods().len()
    )?;
    assert_snapshot!(seen, @r#"
    the list: worker config at generation 0, namespace shop at generation 1, pod job id-1 at generation 1 Running, with a spec: false, complete
    then: pod id-1 removed
    removed id-1, which ended "exited": [("app", Some(3))]
    the sync stream: Err("the worker API failed: code: 'The service is currently unavailable', message: \"the worker could not store a change\"")
    pods left: 0
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A caller that goes away once its change is handed: the store decides the
/// change all the same, and the worker and the watchers hear of it, before
/// the start of a caller that waits.
#[tokio::test(flavor = "current_thread")]
async fn acts_on_a_change_whose_caller_left() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    })
    .await?;
    let (sent, mut received) = mpsc::unbounded_channel();
    let fake = FakeWorker {
        revision: REVISION,
        statuses: Vec::new(),
        sent,
        cut: false,
        later: Mutex::new(None),
        reads: Mutex::new(None),
    };
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, fake));
    let syncing = spawn({
        let role = role.clone();
        let worker = client(control_end).await?;
        async move { role.sync(worker).await }
    });
    role.wait_in_step(true).await;
    while line(&received.recv().await.ok_or("the stream ended")?) != "complete" {}
    let mut events = role.watch();
    let mut seen = String::new();
    {
        let mut call = pin!(role.hand(start("gone", "id-1", spec(RestartPolicy::Always, false))));
        select! {
            biased;
            _ = &mut call => writeln!(seen, "the caller waited")?,
            () = async {} => writeln!(seen, "the caller left")?,
        }
    }
    role.hand(start("stays", "id-2", spec(RestartPolicy::Always, false)))
        .await;
    for _ in 0..2 {
        let request = received.recv().await.ok_or("the stream ended")?;
        writeln!(seen, "sent: {}", line(&request))?;
    }
    for _ in 0..4 {
        writeln!(seen, "event: {:?}", events.recv().await?)?;
    }
    syncing.abort();
    assert_snapshot!(seen, @r#"
    the caller left
    sent: pod gone id-1 at generation 1 Running, with a spec: true
    sent: pod stays id-2 at generation 1 Running, with a spec: true
    event: SendPod { pod_id: "id-1" }
    event: PodChanged { pod_id: "id-1" }
    event: SendPod { pod_id: "id-2" }
    event: PodChanged { pod_id: "id-2" }
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// A namespace's config changed, and then a pod restarted, while the list of a
/// full sync is still going down. The pod waits in the list and is built from
/// the latest records, so the new config goes ahead of it: the pod's new run
/// begins under the config its caller changed first. The worker reads nothing
/// until both are stored, and the list is far longer than the stream's
/// buffers hold.
#[tokio::test(flavor = "current_thread")]
async fn sends_a_pods_config_ahead_of_it() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    })
    .await?;
    let mut large = spec(RestartPolicy::Never, false);
    large.containers[0].environment = [("LARGE".to_owned(), "x".repeat(100_000))].into();
    for number in 0..60 {
        role.hand(start(
            &format!("web-{number:02}"),
            &format!("id-{number:02}"),
            large.clone(),
        ))
        .await;
    }
    let (sent, mut received) = mpsc::unbounded_channel();
    let (read, reads) = oneshot::channel();
    let fake = FakeWorker {
        revision: REVISION,
        statuses: Vec::new(),
        sent,
        cut: false,
        later: Mutex::new(None),
        reads: Mutex::new(Some(reads)),
    };
    let (control_end, worker_end) = duplex(64 * 1024);
    spawn(serve(worker_end, fake));
    let syncing = spawn({
        let role = role.clone();
        let worker = client(control_end).await?;
        async move { role.sync(worker).await }
    });
    role.wait_in_step(true).await;
    let mut changed = namespace("shop");
    if let Some(config) = &mut changed.namespace_config {
        config.resolvers = vec!["9.9.9.9".to_owned()];
    }
    role.configure(Configuration {
        namespaces: vec![changed],
        worker_config: Some(WorkerConfig {
            disable_forward_rule: true,
            ..WorkerConfig::default()
        }),
        ..Configuration::default()
    })
    .await?;
    role.hand(ControlChange::Restart {
        key: key("web-59"),
        spec: None,
        spec_id: String::new(),
    })
    .await;
    let _ = read.send(());
    let mut seen = String::new();
    let mut completed = false;
    loop {
        let said = line(&received.recv().await.ok_or("the stream ended")?);
        // The other pods of the list are left out.
        if !said.contains("at generation 1 Running") {
            writeln!(seen, "{said}")?;
        }
        completed |= said == "complete";
        // The restart queued the pod again after the list, last of all.
        if completed && said.contains("web-59") {
            break;
        }
    }
    syncing.abort();
    assert_snapshot!(seen, @"
    worker config at generation 0
    namespace shop at generation 1
    worker config at generation 1
    namespace shop at generation 2
    pod web-59 id-59 at generation 2 Running, with a spec: true
    complete
    namespace shop at generation 2
    worker config at generation 1
    pod web-59 id-59 at generation 2 Running, with a spec: true
    ");
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The control role's retention sweep, with tokio's clock moved: a pod that
/// does not restart by itself is removed after its namespace's time once its
/// run has ended, and its name is free for a new pod once its worker says that
/// it is gone, while a stopped pod that restarts by itself stays.
#[tokio::test(flavor = "current_thread")]
async fn removes_pods_whose_time_is_up() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    pause();
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(
        database,
        Clock::new(UNIX_EPOCH + Duration::from_secs(1000)),
        places,
        "test".to_owned(),
    );
    let mut seen = String::new();
    without_idling(role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    }))
    .await?;
    for change in [
        start("job", "id-1", spec(RestartPolicy::Never, false)),
        start("server", "id-2", spec(RestartPolicy::Always, false)),
        ControlChange::Stop { key: key("server") },
        ControlChange::TakePodStatus(status("id-1", 1, PodRunState::Ended, Some(1000))),
        ControlChange::TakePodStatus(status("id-2", 1, PodRunState::Ended, Some(1000))),
    ] {
        if let Outcome::Refused(refusal) = without_idling(role.hand(change)).await {
            writeln!(seen, "refused: {refusal}")?;
        }
    }
    let keeping = spawn(role.clone().sweep_pods());
    // The sweep sets its timer by the clock as it stands, before the clock
    // moves.
    yield_now().await;
    let pods = |role: &ControlRole| -> Vec<String> {
        role.database()
            .snapshot()
            .state()
            .pods()
            .values()
            .map(|pod| format!("{} {:?}", pod.name, pod.desired_state()))
            .collect()
    };
    advance(Duration::from_secs(29)).await;
    yield_now().await;
    // A sweep that fired too early has handed its change by now, and the
    // store answers changes in the order handed, so once a change handed
    // after it is answered, the removal would show.
    without_idling(
        role.hand(ControlChange::TakeNamespaceStatus(NamespaceStatus {
            namespace: "none".to_owned(),
            ..NamespaceStatus::default()
        })),
    )
    .await;
    writeln!(seen, "after 29 s: {:?}", pods(&role))?;
    let mut events = role.watch();
    advance(Duration::from_secs(2)).await;
    // The sweep's change is answered by the store's thread, which tokio's
    // clock does not run, so the test waits for the removal's event. The
    // runtime may idle now: a timer is due at the next millisecond, and
    // nothing later than the sweep's time changes what this shows.
    loop {
        match events.recv().await? {
            ControlEffect::SendPodRemoved { .. } => break,
            ControlEffect::SendWorkerConfig
            | ControlEffect::SendNamespaceConfig { .. }
            | ControlEffect::SendNamespaceRemoved { .. }
            | ControlEffect::SendPod { .. }
            | ControlEffect::PodChanged { .. }
            | ControlEffect::PodRemoved { .. }
            | ControlEffect::AlreadyStarted { .. }
            | ControlEffect::ConfigChanged => {}
        }
    }
    writeln!(seen, "after 31 s: {:?}", pods(&role))?;
    role.hand(ControlChange::TakeAbsence {
        pod_id: "id-1".to_owned(),
    })
    .await;
    writeln!(seen, "once it is gone: {:?}", pods(&role))?;
    let again = role
        .hand(start("job", "id-3", spec(RestartPolicy::Never, false)))
        .await;
    writeln!(
        seen,
        "the name again: {}",
        match again {
            Outcome::Stored(_) => "started".to_owned(),
            Outcome::Refused(refusal) => refusal.to_string(),
            Outcome::NotStored(not_stored) => format!("{not_stored:?}"),
        }
    )?;
    keeping.abort();
    assert_snapshot!(seen, @r#"
    after 29 s: ["job Running", "server Stopped"]
    after 31 s: ["job Removed", "server Stopped"]
    once it is gone: ["server Stopped"]
    the name again: started
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The worker's statuses on a full disk are not stored, so the sync stream ends
/// with that, the role is not in step, and nothing is sent to the worker.
#[tokio::test(flavor = "current_thread")]
async fn ends_a_sync_whose_statuses_are_not_stored() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")).test_disk(disk.clone()),
    )
    .await?;
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    })
    .await?;
    role.hand(start("job", "id-1", spec(RestartPolicy::Never, false)))
        .await;
    disk.fill();
    // A full disk still takes a commit into the pages that the store's file has
    // free, so the test starts pods until one is not stored.
    let mut number = 2;
    while let Outcome::Stored(_) = role
        .hand(start(
            &format!("job-{number}"),
            &format!("id-{number}"),
            spec(RestartPolicy::Never, false),
        ))
        .await
    {
        number += 1;
    }
    let (sent, mut received) = mpsc::unbounded_channel();
    let (control_end, worker_end) = duplex(64 * 1024);
    let mut ended = status("id-1", 1, PodRunState::Ended, Some(0));
    if let Some(run) = &mut ended.run {
        run.end_message = "x".repeat(64 * 1024);
    }
    let server = spawn(serve(
        worker_end,
        FakeWorker {
            revision: REVISION,
            statuses: vec![sync_response::Statement::PodStatus(ended)],
            sent,
            cut: false,
            later: Mutex::new(None),
            reads: Mutex::new(None),
        },
    ));
    let synced = role.sync(client(control_end).await?).await;
    server.abort();
    let _ = server.await;
    assert_snapshot!(
        format!(
            "{}, in step: {}, sent: {}",
            synced.err().map(|error| error.to_string()).unwrap_or_default(),
            role.in_step(),
            received.try_recv().is_ok()
        ),
        @"a change of what the worker said was not stored: Full, in step: false, sent: false"
    );
    drop(role);
    threads.finish().await;
    Ok(())
}

/// The retention sweep after a full disk refused its removal: it tries again
/// a minute later, by which the disk has room, and not before.
#[tokio::test(flavor = "current_thread")]
async fn sweeps_again_after_a_full_disk() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let disk = TestDisk::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")).test_disk(disk.clone()),
    )
    .await?;
    pause();
    let places = Places {
        registry: directory.path().join("registry"),
        namespaces: directory.path().join("ns"),
        socket_user: getuid().as_raw(),
        socket_group: getgid().as_raw(),
    };
    fs::create_dir_all(&places.registry)?;
    fs::create_dir_all(&places.namespaces)?;
    let role = ControlRole::new(database, Clock::new(UNIX_EPOCH), places, "test".to_owned());
    without_idling(role.configure(Configuration {
        namespaces: vec![namespace("shop")],
        ..Configuration::default()
    }))
    .await?;
    for change in [
        start("job", "id-1", spec(RestartPolicy::Never, false)),
        ControlChange::TakePodStatus(status("id-1", 1, PodRunState::Ended, Some(0))),
    ] {
        without_idling(role.hand(change)).await;
    }
    disk.fill();
    let mut events = role.watch();
    let sweeping = spawn(role.clone().sweep_pods());
    yield_now().await;
    advance(Duration::from_secs(31)).await;
    turns().await;
    // The store answers changes in the order handed, so once it has refused
    // this one for the full disk, it has refused the sweep's.
    let after =
        without_idling(role.hand(start("other", "id-2", spec(RestartPolicy::Never, false)))).await;
    let mut seen = String::new();
    writeln!(seen, "a start after the sweep's removal: {after:?}")?;
    turns().await;
    disk.make_room();
    advance(Duration::from_secs(59)).await;
    turns().await;
    // The sweep's sleep of no time would end here, had it tried again.
    advance(Duration::from_millis(1)).await;
    turns().await;
    // A refused change changes no record, which would wake the sweep.
    let refused = without_idling(role.hand(ControlChange::Stop { key: key("none") })).await;
    writeln!(seen, "59 s later: {refused:?}, events {}", events.len())?;
    advance(Duration::from_secs(2)).await;
    turns().await;
    // The pod's time is long up, and a sleep of no time ends at the clock's
    // next millisecond.
    advance(Duration::from_millis(1)).await;
    writeln!(
        seen,
        "61 s later: {:?}",
        without_idling(events.recv()).await?
    )?;
    sweeping.abort();
    assert_snapshot!(seen, @r#"
    a start after the sweep's removal: NotStored(Full)
    59 s later: Refused(NoSuchPod { pod: "shop.none" }), events 0
    61 s later: SendPodRemoved { pod_id: "id-1" }
    "#);
    drop(role);
    threads.finish().await;
    Ok(())
}
