//! Integration tests of `pamir-registry-api`: the values both ends work with,
//! each to its message and back, and the service that the schema generates,
//! served on a unix socket and called through its client.

use std::{error::Error, fmt::Write};

use http::Uri;
use insta::assert_snapshot;
use pamir_grpc_transport::{
    LARGEST_MESSAGE,
    sync::{Handed, Handoff},
};
use pamir_registry_api::{
    Key, Limits, Machine, Namespace, SCHEMA_HASH, client,
    schema::{
        self, Complete, GetRegistryRequest, GetRegistryResponse, SyncRequest, SyncResponse,
        registry_service_client::RegistryServiceClient, registry_service_server::RegistryService,
        sync_request, sync_response,
    },
    serve,
};
use tempfile::tempdir;
use tokio::{
    net::{UnixListener, UnixStream},
    spawn,
    sync::mpsc,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

/// A namespace with two keys, given out of order, and one limit.
fn shop() -> Result<Namespace, Box<dyn Error>> {
    let key = |id: &str| Key {
        id: id.to_owned(),
        public_key: "-----BEGIN PUBLIC KEY-----\n".to_owned(),
    };
    Ok(Namespace::new(
        "shop".parse()?,
        "id-shop".to_owned(),
        vec![key("2026-12"), key("2026-11")],
        Limits {
            repository_bytes: Some(21_474_836_480),
            ..Limits::default()
        },
    )?)
}

fn store() -> Result<Machine, Box<dyn Error>> {
    Ok(Machine {
        reserve_bytes: 0,
        content_directory: "/var/lib/containerd/content".parse()?,
        snapshots_directory: "/var/lib/containerd/snapshots".parse()?,
    })
}

/// Each value becomes its message, the keys in order, and reads back as the
/// same value. A reserve of no bytes is one, and a reserve left out is refused,
/// as is each other thing that does not check.
#[test]
fn each_value_reads_back() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let namespace = shop()?;
    let message = schema::Namespace::from(&namespace);
    writeln!(seen, "{message:#?}")?;
    assert_eq!(Namespace::try_from(message.clone())?, namespace);
    let machine = store()?;
    let stored = schema::Machine::from(&machine);
    writeln!(seen, "{stored:#?}")?;
    assert_eq!(Machine::try_from(stored.clone())?, machine);

    let with_key = |id: &str, public_key: &str| {
        let mut changed = message.clone();
        changed.keys[0] = schema::Key {
            id: id.to_owned(),
            public_key: public_key.to_owned(),
        };
        changed
    };
    for (case, refused) in [
        (
            "a namespace that leads elsewhere",
            schema::Namespace {
                namespace: "..".to_owned(),
                ..message.clone()
            },
        ),
        (
            "no limits",
            schema::Namespace {
                limits: None,
                ..message.clone()
            },
        ),
        (
            "no id",
            schema::Namespace {
                id: String::new(),
                ..message.clone()
            },
        ),
        ("a key's id twice", with_key("2026-12", "k")),
        ("a key with no id", with_key("", "k")),
        ("a line break in an id", with_key("a\nb", "k")),
        ("an empty key", with_key("a", "")),
        ("a NUL in a key", with_key("a", "k\0")),
    ] {
        writeln!(
            seen,
            "{case}: {}",
            Namespace::try_from(refused)
                .map_or_else(|error| error.to_string(), |_| "taken".to_owned())
        )?;
    }
    for (case, refused) in [
        (
            "no reserve",
            schema::Machine {
                reserve_bytes: None,
                ..stored.clone()
            },
        ),
        (
            "a directory that climbs",
            schema::Machine {
                content_directory: "/var/lib/../content".to_owned(),
                ..stored.clone()
            },
        ),
        (
            "no directory",
            schema::Machine {
                snapshots_directory: String::new(),
                ..stored
            },
        ),
    ] {
        writeln!(
            seen,
            "{case}: {}",
            Machine::try_from(refused)
                .map_or_else(|error| error.to_string(), |_| "taken".to_owned())
        )?;
    }
    assert_snapshot!(seen, @r#"
    Namespace {
        namespace: "shop",
        keys: [
            Key {
                id: "2026-11",
                public_key: "-----BEGIN PUBLIC KEY-----\n",
            },
            Key {
                id: "2026-12",
                public_key: "-----BEGIN PUBLIC KEY-----\n",
            },
        ],
        limits: Some(
            Limits {
                push_bytes: None,
                repository_bytes: Some(
                    21474836480,
                ),
                namespace_bytes: None,
            },
        ),
        id: "id-shop",
    }
    Machine {
        reserve_bytes: Some(
            0,
        ),
        content_directory: "/var/lib/containerd/content",
        snapshots_directory: "/var/lib/containerd/snapshots",
    }
    a namespace that leads elsewhere: `namespace` "..": a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    no limits: `limits` is not given
    no id: `id` is not given
    a key's id twice: two of the `keys` have the id "2026-12"
    a key with no id: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    a line break in an id: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    an empty key: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    a NUL in a key: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    no reserve: `reserve_bytes` is not given
    a directory that climbs: `content_directory` "/var/lib/../content": a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`
    no directory: `snapshots_directory` "": a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`
    "#);
    Ok(())
}

/// A registry that hands each sync stream over to the test.
struct Registry(Handoff<Streaming<SyncRequest>, SyncResponse>);

#[tonic::async_trait]
impl RegistryService for Registry {
    async fn get_registry(
        &self,
        request: Request<GetRegistryRequest>,
    ) -> Result<Response<GetRegistryResponse>, Status> {
        Ok(Response::new(GetRegistryResponse {
            release: format!("registry, asked by {}", request.into_inner().release),
            schema_hash: SCHEMA_HASH.to_vec(),
        }))
    }

    type SyncStream = ReceiverStream<Result<SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        self.0.hand(request.into_inner()).map(Response::new)
    }
}

/// The end that dials serves, and the end that accepts calls: the first call,
/// and then a stream each way, a message of several MiB on it. One past the
/// largest is refused as it is received.
#[tokio::test(flavor = "current_thread")]
async fn serves_on_the_connection_it_dialed() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let directory = tempdir()?;
    let path = directory.path().join("registry-api.sock");
    let listener = UnixListener::bind(&path)?;
    let (handoff, mut streams) = Handoff::new();
    spawn(serve(UnixStream::connect(&path).await?, Registry(handoff)));
    let (connection, _) = listener.accept().await?;
    let mut pamird = client(pamir_grpc_transport::client(connection).await?);
    let known = pamird
        .get_registry(GetRegistryRequest {
            release: "pamird".to_owned(),
            schema_hash: SCHEMA_HASH.to_vec(),
        })
        .await?
        .into_inner();
    writeln!(
        seen,
        "{}, of the same schema: {}",
        known.release,
        known.schema_hash == SCHEMA_HASH
    )?;
    let (requests, outgoing) = mpsc::channel(1);
    let mut answers = pamird
        .sync(ReceiverStream::new(outgoing))
        .await?
        .into_inner();
    let Handed {
        mut incoming,
        outgoing,
    } = streams.recv().await.ok_or("no stream was opened")?;
    requests
        .send(SyncRequest {
            statement: Some(sync_request::Statement::Machine((&store()?).into())),
        })
        .await?;
    writeln!(
        seen,
        "the registry read a statement: {}",
        incoming
            .message()
            .await?
            .is_some_and(|request| request.statement.is_some())
    )?;
    // tonic takes messages of up to 4 MiB by default.
    let mut large = schema::Machine::from(&store()?);
    large.content_directory = "c".repeat(LARGEST_MESSAGE - 1024);
    requests
        .send(SyncRequest {
            statement: Some(sync_request::Statement::Machine(large)),
        })
        .await?;
    writeln!(
        seen,
        "and one near the largest: {}",
        incoming
            .message()
            .await?
            .is_some_and(|request| request.statement.is_some())
    )?;
    outgoing
        .send(Ok(SyncResponse {
            statement: Some(sync_response::Statement::Complete(Complete {})),
        }))
        .await?;
    writeln!(seen, "pamird read {:?}", answers.message().await?)?;

    // A pamird that holds itself to no limit, on a connection of its own.
    let (handoff, mut streams) = Handoff::new();
    spawn(serve(UnixStream::connect(&path).await?, Registry(handoff)));
    let (connection, _) = listener.accept().await?;
    let mut pamird = RegistryServiceClient::with_origin(
        pamir_grpc_transport::client(connection).await?,
        Uri::from_static("http://registry"),
    );
    let (requests, outgoing) = mpsc::channel(1);
    let _answers = pamird.sync(ReceiverStream::new(outgoing)).await?;
    let Handed { mut incoming, .. } = streams.recv().await.ok_or("no stream was opened")?;
    let mut larger = schema::Machine::from(&store()?);
    larger.content_directory = "c".repeat(LARGEST_MESSAGE);
    requests
        .send(SyncRequest {
            statement: Some(sync_request::Statement::Machine(larger)),
        })
        .await?;
    let refused = incoming
        .message()
        .await
        .err()
        .ok_or("the registry took it")?;
    writeln!(seen, "one past the largest: {}", refused.message())?;
    assert_snapshot!(seen, @"
    registry, asked by pamird, of the same schema: true
    the registry read a statement: true
    and one near the largest: true
    pamird read Some(SyncResponse { statement: Some(Complete(Complete)) })
    one past the largest: Error, decoded message length too large: found 5242923 bytes, the limit is: 5242880 bytes
    ");
    Ok(())
}
