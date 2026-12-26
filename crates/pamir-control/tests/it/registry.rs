//! The control role's end of the registry API, with the test as the registry:
//! it dials the control role's socket, serves the service that the API's schema
//! generates on the connection, and reads what the control role says.

use std::{
    error::Error,
    fmt::Write as _,
    fs::{self, metadata},
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Mutex,
    time::{Duration, UNIX_EPOCH},
};

use insta::assert_snapshot;
use pamir_control::{directories::Places, role::ControlRole};
use pamir_database::{Database, Outcome, Settings};
use pamir_grpc_transport::sync::{Handed, Handoff};
use pamir_records::{
    control::{
        Configuration, Control, ControlChange,
        schema::{RegistryKey, RegistryLimits},
    },
    shared::schema::WorkerConfig,
};
use pamir_registry_api::{
    SCHEMA_HASH,
    schema::{
        Complete, GetRegistryRequest, GetRegistryResponse, SyncRequest, SyncResponse,
        registry_service_server::RegistryService, sync_request::Statement, sync_response,
    },
    serve,
};
use pamir_service_lifecycle::{Clock, TestThreads};
use rustix::process::{getgid, getuid};
use tempfile::{tempdir, tempdir_in};
use tokio::{
    io::duplex,
    join,
    net::UnixStream,
    spawn,
    sync::mpsc,
    time::{pause, sleep},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use super::{FakeWorker, holding_the_loop, namespace, without_idling};

/// A registry that says it has the schema `schema_hash`, and hands each sync
/// stream over to the test. It answers no pamird that does not say its own.
struct FakeRegistry {
    schema_hash: [u8; 32],
    streams: Handoff<Streaming<SyncRequest>, SyncResponse>,
}

#[tonic::async_trait]
impl RegistryService for FakeRegistry {
    async fn get_registry(
        &self,
        request: Request<GetRegistryRequest>,
    ) -> Result<Response<GetRegistryResponse>, Status> {
        if request.into_inner().schema_hash != SCHEMA_HASH {
            return Err(Status::failed_precondition("pamird has another schema"));
        }
        Ok(Response::new(GetRegistryResponse {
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

/// A line of what the control role told the registry. A namespace's id is
/// random, so it is shown by its place among the `ids` told of so far.
async fn told(
    stream: &mut Streaming<SyncRequest>,
    ids: &mut Vec<String>,
) -> Result<String, Box<dyn Error>> {
    let Some(request) = stream.message().await? else {
        return Ok("the stream ended".to_owned());
    };
    Ok(match request.statement {
        Some(Statement::Machine(machine)) => format!(
            "machine with {:?} in reserve, content in {}",
            machine.reserve_bytes, machine.content_directory
        ),
        Some(Statement::Namespace(namespace)) => format!(
            "namespace {} of id #{} with keys {:?}, {:?} a push",
            namespace.namespace,
            ids.iter()
                .position(|id| *id == namespace.id)
                .unwrap_or_else(|| {
                    ids.push(namespace.id.clone());
                    ids.len() - 1
                }),
            namespace
                .keys
                .iter()
                .map(|key| key.id.as_str())
                .collect::<Vec<_>>(),
            namespace.limits.and_then(|limits| limits.push_bytes)
        ),
        Some(Statement::Complete(_)) => "complete".to_owned(),
        Some(Statement::NamespaceRemoved(removed)) => {
            format!("namespace {} removed", removed.namespace)
        }
        None => "nothing".to_owned(),
    })
}

/// The registry told of the machine and of each namespace, and then of each
/// change. There is no socket to dial until a worker has named both directories
/// of containerd's store by host paths. It is then bound once, and only root
/// may open it, since the list holds every namespace's keys. So the first list
/// names the machine, with the directories that the latest worker named. A
/// namespace removed and made again before the registry is told of either is
/// told of by its new id, and one whose directory could not be made is told of
/// again once it is. A connection ends with its stream, and the next one's list
/// leaves out a namespace removed meanwhile. A second connection takes the
/// place of the first, and a registry of another schema is told nothing.
/// tokio's clock is paused, so a wait takes no time.
#[tokio::test(flavor = "current_thread")]
async fn keeps_the_registry_in_step() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let (database, _) = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("store")),
    )
    .await?;
    pause();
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
    let role = ControlRole::new(
        database,
        Clock::new(UNIX_EPOCH),
        places.clone(),
        "test".to_owned(),
    );
    let keeping = spawn(role.clone().keep_directories());
    let mut shop = namespace("shop");
    shop.registry_keys = vec![RegistryKey {
        id: "key-1".to_owned(),
        public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
    }];
    shop.registry_limits = Some(RegistryLimits {
        push_bytes: Some(1 << 30),
        ..RegistryLimits::default()
    });
    without_idling(role.configure(Configuration {
        namespaces: vec![shop, namespace("edge")],
        ..Configuration::default()
    }))
    .await?;
    let mut seen = String::new();
    let mut ids = Vec::new();
    let mut syncing = Vec::new();
    let mut bound = Vec::new();
    let last = [
        "/var/lib/containerd/content",
        "/var/lib/containerd/snapshots",
    ];
    for store in [
        ["", ""],
        ["/old/content", ""],
        ["/old/content", "snapshots"],
        ["/old/content", "/old/snapshots"],
        last,
    ] {
        let (control_end, worker_end) = duplex(64 * 1024);
        let (sent, received) = mpsc::unbounded_channel();
        let serving = spawn(pamir_worker_api::serve(
            worker_end,
            FakeWorker {
                schema_hash: pamir_worker_api::SCHEMA_HASH,
                store,
                statuses: Vec::new(),
                cut: false,
                sent,
                later: Mutex::new(None),
                reads: Mutex::new(None),
            },
        ));
        let worker = pamir_worker_api::client(pamir_grpc_transport::client(control_end).await?);
        let control = role.clone();
        let stream = spawn(async move { control.sync(worker).await });
        without_idling(role.wait_in_step(true)).await;
        bound.extend(metadata(&places.registry_socket).map(|socket| socket.ino()));
        writeln!(
            seen,
            "in step with a worker that names {store:?}, the socket's mode: {:?}",
            metadata(&places.registry_socket)
                .ok()
                .map(|socket| format!("{:o}", socket.permissions().mode() & 0o7777))
        )?;
        if store == last {
            // The fake's stream lasts while something reads what it was sent.
            syncing.push((stream, received));
        } else {
            serving.abort();
            writeln!(
                seen,
                "that worker's stream broke: {}",
                stream.await?.is_err()
            )?;
        }
    }

    writeln!(
        seen,
        "the socket is the same for each: {}",
        bound.len() == 2 && bound[0] == bound[1]
    )?;

    let (streams, mut handed) = Handoff::new();
    let first = spawn(serve(
        UnixStream::connect(&places.registry_socket).await?,
        FakeRegistry {
            schema_hash: SCHEMA_HASH,
            streams,
        },
    ));
    let Handed {
        mut incoming,
        outgoing,
    } = handed.recv().await.ok_or("no stream was opened")?;
    outgoing
        .send(Ok(SyncResponse {
            statement: Some(sync_response::Statement::Complete(Complete {})),
        }))
        .await?;
    for _ in 0..4 {
        writeln!(seen, "the list: {}", told(&mut incoming, &mut ids).await?)?;
    }
    // Another worker takes the place of the last, with its store elsewhere.
    let (control_end, worker_end) = duplex(64 * 1024);
    let (sent, received) = mpsc::unbounded_channel();
    spawn(pamir_worker_api::serve(
        worker_end,
        FakeWorker {
            schema_hash: pamir_worker_api::SCHEMA_HASH,
            store: ["/new/content", "/new/snapshots"],
            statuses: Vec::new(),
            cut: false,
            sent,
            later: Mutex::new(None),
            reads: Mutex::new(None),
        },
    ));
    let worker = pamir_worker_api::client(pamir_grpc_transport::client(control_end).await?);
    let control = role.clone();
    let stream = spawn(async move { control.sync(worker).await });
    syncing.push((stream, received));
    writeln!(
        seen,
        "another store: {}",
        told(&mut incoming, &mut ids).await?
    )?;
    without_idling(role.configure(Configuration {
        worker_config: Some(WorkerConfig {
            store_reserve_bytes: Some(1000),
            ..WorkerConfig::default()
        }),
        removed_namespaces: vec!["edge".to_owned()],
        ..Configuration::default()
    }))
    .await?;
    for _ in 0..3 {
        writeln!(seen, "a config: {}", told(&mut incoming, &mut ids).await?)?;
    }

    // The third change is handed last, and the loop is kept from its other
    // tasks until the store has answered it, and so the two before it. So the
    // control role acts on both before it sends anything.
    let (removed, made, _) = join!(
        biased;
        role.configure(Configuration {
            removed_namespaces: vec!["shop".to_owned()],
            ..Configuration::default()
        }),
        role.configure(Configuration {
            namespaces: vec![namespace("shop")],
            ..Configuration::default()
        }),
        async { holding_the_loop(role.database().change(ControlChange::Configure(Configuration::default()))).await },
    );
    writeln!(
        seen,
        "removed and made again: {}",
        [removed?, made?]
            .iter()
            .all(|outcome| matches!(outcome, Outcome::Stored(_)))
    )?;
    for _ in 0..2 {
        writeln!(seen, "  {}", told(&mut incoming, &mut ids).await?)?;
    }

    // A file stands where a namespace's directory goes.
    let blocked = places.namespaces.join("web");
    fs::write(&blocked, "")?;
    without_idling(role.configure(Configuration {
        namespaces: vec![namespace("web")],
        ..Configuration::default()
    }))
    .await?;
    let mut last = String::new();
    while !last.contains("web") {
        last = told(&mut incoming, &mut ids).await?;
    }
    fs::remove_file(&blocked)?;
    let mut last = String::new();
    while !last.contains("web") {
        last = told(&mut incoming, &mut ids).await?;
    }
    writeln!(
        seen,
        "told again of web, once its directory is made: {}",
        blocked.is_dir()
    )?;

    drop(outgoing);
    without_idling(role.configure(Configuration {
        removed_namespaces: vec!["web".to_owned()],
        ..Configuration::default()
    }))
    .await?;
    first.await??;
    let (streams, mut handed) = Handoff::new();
    let second = spawn(serve(
        UnixStream::connect(&places.registry_socket).await?,
        FakeRegistry {
            schema_hash: SCHEMA_HASH,
            streams,
        },
    ));
    let mut stream = handed.recv().await.ok_or("no stream was opened")?;
    writeln!(
        seen,
        "its connection ended with its stream, and on the next:"
    )?;
    for _ in 0..3 {
        writeln!(seen, "  {}", told(&mut stream.incoming, &mut ids).await?)?;
    }

    let (streams, mut later) = Handoff::new();
    spawn(serve(
        UnixStream::connect(&places.registry_socket).await?,
        FakeRegistry {
            schema_hash: SCHEMA_HASH,
            streams,
        },
    ));
    let held = later.recv().await.ok_or("no stream was opened")?;
    writeln!(
        seen,
        "another connection, and the one before it ended: {}",
        second.await.is_ok()
    )?;
    drop(held);
    let (streams, mut other) = Handoff::new();
    let serving = spawn(serve(
        UnixStream::connect(&places.registry_socket).await?,
        FakeRegistry {
            schema_hash: [7; 32],
            streams,
        },
    ));
    sleep(Duration::from_secs(3600)).await;
    writeln!(
        seen,
        "a registry of another schema, in an hour: a stream {}, its connection ended {}",
        other.try_recv().is_ok(),
        serving.is_finished()
    )?;
    assert_snapshot!(seen, @r#"
    in step with a worker that names ["", ""], the socket's mode: None
    that worker's stream broke: true
    in step with a worker that names ["/old/content", ""], the socket's mode: None
    that worker's stream broke: true
    in step with a worker that names ["/old/content", "snapshots"], the socket's mode: None
    that worker's stream broke: true
    in step with a worker that names ["/old/content", "/old/snapshots"], the socket's mode: Some("600")
    that worker's stream broke: true
    in step with a worker that names ["/var/lib/containerd/content", "/var/lib/containerd/snapshots"], the socket's mode: Some("600")
    the socket is the same for each: true
    the list: machine with Some(5000000000) in reserve, content in /var/lib/containerd/content
    the list: namespace edge of id #0 with keys [], None a push
    the list: namespace shop of id #1 with keys ["key-1"], Some(1073741824) a push
    the list: complete
    another store: machine with Some(5000000000) in reserve, content in /new/content
    a config: namespace edge removed
    a config: machine with Some(1000) in reserve, content in /new/content
    a config: namespace shop of id #1 with keys ["key-1"], Some(1073741824) a push
    removed and made again: true
      machine with Some(1000) in reserve, content in /new/content
      namespace shop of id #2 with keys [], None a push
    told again of web, once its directory is made: true
    its connection ended with its stream, and on the next:
      machine with Some(1000) in reserve, content in /new/content
      namespace shop of id #2 with keys [], None a push
      complete
    another connection, and the one before it ended: true
    a registry of another schema, in an hour: a stream false, its connection ended false
    "#);
    keeping.abort();
    for (stream, _) in syncing {
        stream.abort();
    }
    drop(role);
    threads.finish().await;
    Ok(())
}
