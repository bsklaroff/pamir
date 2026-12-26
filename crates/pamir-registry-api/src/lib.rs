//! The registry API, through which pamird's control role tells the registry
//! what it may serve. The registry dials pamird's socket and serves the API on
//! the connection, and the control role is its only client.
//!
//! The crate holds the schema, the code generated from it, and the checked
//! values both ends work with. A message is only a value's form on its way:
//! each end turns a message into its value as it takes it, by the value's own
//! constructor, and decides from the value. See
//! `docs/reference/internals/registry-api.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use http::Uri;
use pamir_grpc_transport::{Connection, LARGEST_MESSAGE};
use pamir_identifiers::{self as name, HostPath, NameError};
use tokio::io::{AsyncRead, AsyncWrite};

/// The registry API's schema: the `pamir.registry` package.
#[expect(
    clippy::allow_attributes_without_reason,
    reason = "tonic's generated code allows lints without one"
)]
pub mod schema {
    tonic::include_proto!("pamir.registry");
}

use schema::{
    registry_service_client::RegistryServiceClient,
    registry_service_server::{RegistryService, RegistryServiceServer},
};

/// The SHA-256 hash of the registry API's schema that this build has, its
/// comments among it. Two ends whose hashes differ exchange nothing.
pub const SCHEMA_HASH: [u8; 32] = include!(concat!(env!("OUT_DIR"), "/schema_hash.rs"));

/// The origin a request names. Nothing dials it: the connection is given.
const ORIGIN: &str = "http://registry";

/// Serves `service` on `connection`, as the registry does on the connection it
/// dialed, until the connection ends.
pub async fn serve<C, S>(connection: C, service: S) -> Result<(), hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: RegistryService,
{
    let service = RegistryServiceServer::new(service)
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE);
    pamir_grpc_transport::serve(connection, service).await
}

/// The client of the service that the registry serves at the far end of
/// `connection`.
pub fn client(connection: Connection) -> RegistryServiceClient<Connection> {
    RegistryServiceClient::with_origin(connection, Uri::from_static(ORIGIN))
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE)
}

/// A public key that may have signed one of the namespace's tokens. The
/// registry defines the key's text and its one algorithm.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    /// The id a token names its key by (`kid`). It holds no control character.
    pub id: String,
    /// The key itself. It may hold newlines, as a PEM key does, and no NUL.
    pub public_key: String,
}

/// The limits on what a namespace's registry may hold. Each is a number of
/// bytes, and `None` where the namespace's config sets none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Limits {
    /// The most one push may bring.
    pub push_bytes: Option<u64>,
    /// The most one repository may hold, a blob that two hold counting in each.
    pub repository_bytes: Option<u64>,
    /// The most the namespace's repositories may hold together.
    pub namespace_bytes: Option<u64>,
}

/// A namespace whose registry is served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace {
    namespace: name::Namespace,
    id: String,
    keys: Vec<Key>,
    limits: Limits,
}

impl Namespace {
    /// Sorts the keys by id. Fails if two have one id, if an id is empty or
    /// holds a control character, or if a key is empty or holds a NUL. Fails
    /// too if the namespace has no id. A namespace with no key has a registry
    /// that no token opens.
    pub fn new(
        namespace: name::Namespace,
        id: String,
        mut keys: Vec<Key>,
        limits: Limits,
    ) -> Result<Self, ShapeError> {
        let unfit = |key: &Key| {
            key.id.is_empty()
                || key.id.chars().any(char::is_control)
                || key.public_key.is_empty()
                || key.public_key.contains('\0')
        };
        if id.is_empty() {
            return Err(ShapeError::Missing { field: "id" });
        }
        if keys.iter().any(unfit) {
            return Err(ShapeError::Key);
        }
        keys.sort_by(|first, second| first.id.cmp(&second.id));
        if let Some((key, _)) = keys
            .iter()
            .zip(keys.iter().skip(1))
            .find(|(first, second)| first.id == second.id)
        {
            return Err(ShapeError::RepeatedKey { id: key.id.clone() });
        }
        Ok(Self {
            namespace,
            id,
            keys,
            limits,
        })
    }

    pub fn namespace(&self) -> &name::Namespace {
        &self.namespace
    }

    /// The id that tells the namespace from another made with its name.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn keys(&self) -> &[Key] {
        &self.keys
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }
}

impl From<&Namespace> for schema::Namespace {
    fn from(namespace: &Namespace) -> Self {
        Self {
            namespace: namespace.namespace.to_string(),
            id: namespace.id.clone(),
            keys: namespace
                .keys
                .iter()
                .map(|key| schema::Key {
                    id: key.id.clone(),
                    public_key: key.public_key.clone(),
                })
                .collect(),
            limits: Some(schema::Limits {
                push_bytes: namespace.limits.push_bytes,
                repository_bytes: namespace.limits.repository_bytes,
                namespace_bytes: namespace.limits.namespace_bytes,
            }),
        }
    }
}

impl TryFrom<schema::Namespace> for Namespace {
    type Error = ShapeError;

    fn try_from(message: schema::Namespace) -> Result<Self, ShapeError> {
        let limits = message
            .limits
            .ok_or(ShapeError::Missing { field: "limits" })?;
        Self::new(
            message
                .namespace
                .parse()
                .map_err(|error: NameError| ShapeError::Value {
                    field: "namespace",
                    text: message.namespace.clone(),
                    reason: error.to_string(),
                })?,
            message.id,
            message
                .keys
                .into_iter()
                .map(|key| Key {
                    id: key.id,
                    public_key: key.public_key,
                })
                .collect(),
            Limits {
                push_bytes: limits.push_bytes,
                repository_bytes: limits.repository_bytes,
                namespace_bytes: limits.namespace_bytes,
            },
        )
    }
}

/// The machine's image store, as the registry has to know it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    /// The free space the image store holds back. While less is free the
    /// registry refuses a push.
    pub reserve_bytes: u64,
    /// The directory that holds containerd's content.
    pub content_directory: HostPath,
    /// The directory that holds containerd's snapshots.
    pub snapshots_directory: HostPath,
}

impl From<&Machine> for schema::Machine {
    fn from(machine: &Machine) -> Self {
        Self {
            reserve_bytes: Some(machine.reserve_bytes),
            content_directory: machine.content_directory.to_string(),
            snapshots_directory: machine.snapshots_directory.to_string(),
        }
    }
}

impl TryFrom<schema::Machine> for Machine {
    type Error = ShapeError;

    fn try_from(message: schema::Machine) -> Result<Self, ShapeError> {
        let directory = |field, path: &str| {
            path.parse::<HostPath>().map_err(|error| ShapeError::Value {
                field,
                text: path.to_owned(),
                reason: error.to_string(),
            })
        };
        Ok(Self {
            reserve_bytes: message.reserve_bytes.ok_or(ShapeError::Missing {
                field: "reserve_bytes",
            })?,
            content_directory: directory("content_directory", &message.content_directory)?,
            snapshots_directory: directory("snapshots_directory", &message.snapshots_directory)?,
        })
    }
}

/// A value whose parts the registry may not be told, or a message that holds
/// no such value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShapeError {
    /// Two keys have one id.
    RepeatedKey { id: String },
    /// A key's id is empty or holds a control character, or the key is empty
    /// or holds a NUL.
    Key,
    /// The text of a field is no value of its type, such as a name that is no
    /// DNS label.
    Value {
        field: &'static str,
        text: String,
        reason: String,
    },
    /// A field that a message always holds is unset.
    Missing { field: &'static str },
}

impl Display for ShapeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::RepeatedKey { id } => write!(formatter, "two of the `keys` have the id {id:?}"),
            Self::Key => formatter.write_str(
                "a key's id is not empty and holds no control character, and its key is not empty \
                 and holds no NUL",
            ),
            Self::Value {
                field,
                text,
                reason,
            } => write!(formatter, "`{field}` {text:?}: {reason}"),
            Self::Missing { field } => write!(formatter, "`{field}` is not given"),
        }
    }
}

impl Error for ShapeError {}
