//! The control role's end of the registry API: the socket the registry dials,
//! and the sync stream that keeps the registry in step on the connection it
//! dials with. The control role holds one connection at a time, and calls the
//! service that the registry serves on it.
//!
//! The control role sends the registry the machine's image store, whose
//! directories it has from the worker role, and each namespace. The socket is
//! bound once the worker has named those directories, so no list is ever sent
//! without them.

use std::{
    fmt::{self, Display, Formatter},
    io,
    sync::Mutex,
};

use pamir_grpc_transport::{
    Connection, outbox,
    sync::{Behind, STREAM_BUFFER, Sending, changes},
};
use pamir_identifiers::HostPath;
use pamir_records::{
    control::{ControlEffect, fill_worker_config},
    messages::{MessageError, registry},
};
use pamir_registry_api::{
    Machine, SCHEMA_HASH, client,
    schema::{
        Complete, GetRegistryRequest, NamespaceRemoved, SyncRequest,
        registry_service_client::RegistryServiceClient, sync_request::Statement,
    },
};
use pamir_service_lifecycle::socket::{bind, hold_one};
use tokio::{net::UnixStream, spawn, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;
use tracing::{error, warn};

use crate::role::{ControlRole, lock};

/// The mode of the socket the registry dials. The registry is root, and the
/// relay, which is not, has no business there.
const SOCKET_MODE: u32 = 0o600;

/// The directories in which containerd keeps its store, as a worker names them.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Store {
    content_directory: HostPath,
    snapshots_directory: HostPath,
}

/// The control role's state for the registry.
#[derive(Default)]
pub(crate) struct RegistryEnd {
    /// Where the worker says containerd keeps its store. The socket is bound
    /// once this is known.
    store: Mutex<Option<Store>>,
    sending: Sending<Item>,
}

/// One thing the registry is told, built from the latest records when it is
/// sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Item {
    Machine,
    Namespace(String),
    Complete,
    NamespaceRemoved(String),
}

impl outbox::Item for Item {
    fn coalesces(&self) -> bool {
        match self {
            Item::Machine | Item::Namespace(_) => true,
            Item::Complete | Item::NamespaceRemoved(_) => false,
        }
    }
}

/// The reason a sync stream with the registry ended.
#[derive(Debug)]
enum StreamError {
    /// A call failed, or the stream broke.
    Call(Status),
    /// The registry was built with another schema of the registry API.
    Schema { release: String },
    /// The registry left too much of what it is told unread.
    Behind(Behind),
}

impl Display for StreamError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Call(status) => write!(formatter, "the registry API failed: {status}"),
            StreamError::Schema { release } => write!(
                formatter,
                "the registry, of release {release:?}, was built with another schema of the \
                 registry API than this pamird, and is told nothing until `pamir install` \
                 restarts it"
            ),
            StreamError::Behind(behind) => Display::fmt(behind, formatter),
        }
    }
}

impl From<Status> for StreamError {
    fn from(status: Status) -> StreamError {
        StreamError::Call(status)
    }
}

impl From<Behind> for StreamError {
    fn from(behind: Behind) -> StreamError {
        StreamError::Behind(behind)
    }
}

impl ControlRole {
    /// Takes where the worker says containerd keeps its store, and binds the
    /// socket the registry dials, the first time it is said. A worker that says
    /// nothing of it leaves the socket unbound, and so does one that names no
    /// host path, which is logged.
    pub(crate) fn hold_store(&self, content: &str, snapshots: &str) -> io::Result<()> {
        if content.is_empty() || snapshots.is_empty() {
            return Ok(());
        }
        let parsed = |holds: &str, directory: &str| {
            directory
                .parse::<HostPath>()
                .inspect_err(|error| {
                    error!(
                        "no registry is served, since containerd's directory of {holds} is \
                         `{directory}`: {error}"
                    );
                })
                .ok()
        };
        let (Some(content_directory), Some(snapshots_directory)) =
            (parsed("content", content), parsed("snapshots", snapshots))
        else {
            return Ok(());
        };
        let store = Store {
            content_directory,
            snapshots_directory,
        };
        let end = &self.shared.registry;
        let mut held = lock(&end.store);
        if held.is_none() {
            let listener = bind(&self.shared.places.registry_socket, SOCKET_MODE, None)?;
            let role = self.clone();
            spawn(hold_one(listener, move |connection| {
                role.clone().call_registry(connection)
            }));
        }
        *held = Some(store);
        end.sending.push(Item::Machine);
        Ok(())
    }

    /// Tells the registry of the machine and of every namespace again, where a
    /// stream is open. The registry looks again at each for what it needs to
    /// serve it, such as the namespace's socket directory.
    pub(crate) fn tell_registry(&self) {
        let sending = &self.shared.registry.sending;
        sending.push(Item::Machine);
        for namespace in self.database().snapshot().state().namespaces().keys() {
            sending.push(Item::Namespace(namespace.clone()));
        }
    }

    /// Tells the registry what a stored change means for it. Of a config that
    /// changed it is told once the namespaces' directories are made.
    pub(crate) fn act_for_registry(&self, effect: &ControlEffect) {
        match effect {
            ControlEffect::SendNamespaceRemoved { namespace } => {
                self.shared
                    .registry
                    .sending
                    .push(Item::NamespaceRemoved(namespace.clone()));
            }
            ControlEffect::ConfigChanged
            | ControlEffect::SendWorkerConfig
            | ControlEffect::SendNamespaceConfig { .. }
            | ControlEffect::SendPod { .. }
            | ControlEffect::SendPodRemoved { .. }
            | ControlEffect::PodChanged { .. }
            | ControlEffect::PodRemoved { .. }
            | ControlEffect::AlreadyStarted { .. } => {}
        }
    }

    /// Calls the registry on a connection it made. The connection ends with its
    /// one sync stream, and the registry then dials again.
    async fn call_registry(self, connection: UnixStream) {
        let connection = match pamir_grpc_transport::client(connection).await {
            Ok(connection) => connection,
            Err(error) => {
                warn!("the registry's connection failed: {error}");
                return;
            }
        };
        match self.sync_registry(client(connection.clone())).await {
            Err(error @ StreamError::Schema { .. }) => {
                warn!("{error}");
                // The connection is kept, since the registry would otherwise
                // dial again for nothing.
                connection.ended().await;
            }
            Err(error @ (StreamError::Call(_) | StreamError::Behind(_))) => {
                warn!("the sync stream with the registry ended: {error}");
            }
            Ok(()) => warn!("the sync stream with the registry ended"),
        }
    }

    /// Runs one sync stream with the registry: everything it should hold, and
    /// then each change, until the stream ends.
    async fn sync_registry(
        &self,
        mut registry: RegistryServiceClient<Connection>,
    ) -> Result<(), StreamError> {
        let known = registry
            .get_registry(GetRegistryRequest {
                release: self.shared.release.clone(),
                schema_hash: SCHEMA_HASH.to_vec(),
            })
            .await?
            .into_inner();
        if known.schema_hash != SCHEMA_HASH {
            return Err(StreamError::Schema {
                release: known.release,
            });
        }
        let (requests, outgoing) = mpsc::channel(STREAM_BUFFER);
        let mut incoming = registry
            .sync(ReceiverStream::new(outgoing))
            .await?
            .into_inner();
        let outbox = {
            let snapshot = self.database().snapshot();
            let namespaces = snapshot.state().namespaces().keys();
            self.shared.registry.sending.open(
                [Item::Machine]
                    .into_iter()
                    .chain(namespaces.map(|namespace| Item::Namespace(namespace.clone())))
                    .chain([Item::Complete]),
            )
        };
        // The registry says `Complete`, and has nothing else to say.
        let reading = async { Ok(changes(&mut incoming, drop).await?) };
        // Each item is sent as the latest records give it.
        let request = |item| {
            let statement = self.registry_statement(&item).unwrap_or_else(|error| {
                // The control role stores no config that this refuses.
                error!("no message to the registry is made of {item:?}: {error}");
                None
            });
            statement.map(|statement| SyncRequest {
                statement: Some(statement),
            })
        };
        outbox.keep(&requests, request, reading).await
    }

    /// The statement an item sends, from the latest records: none for a
    /// namespace that is gone, and none for a removal of one that is there
    /// again.
    fn registry_statement(&self, item: &Item) -> Result<Option<Statement>, MessageError> {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        Ok(match item {
            Item::Machine => {
                let Some(store) = lock(&self.shared.registry.store).clone() else {
                    return Ok(None);
                };
                let config =
                    fill_worker_config(&state.worker_config().cloned().unwrap_or_default());
                let machine = Machine {
                    reserve_bytes: config.store_reserve_bytes.unwrap_or_default(),
                    content_directory: store.content_directory,
                    snapshots_directory: store.snapshots_directory,
                };
                Some(Statement::Machine((&machine).into()))
            }
            Item::Namespace(namespace) => match state.namespace(namespace) {
                Some(section) => Some(Statement::Namespace(
                    (&registry::namespace(section)?).into(),
                )),
                None => None,
            },
            Item::Complete => Some(Statement::Complete(Complete {})),
            Item::NamespaceRemoved(namespace) => state.namespace(namespace).is_none().then(|| {
                Statement::NamespaceRemoved(NamespaceRemoved {
                    namespace: namespace.clone(),
                })
            }),
        })
    }
}
