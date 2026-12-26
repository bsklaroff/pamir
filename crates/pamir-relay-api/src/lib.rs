//! The relay API, through which pamird's worker role tells the relay what to
//! carry, and the relay answers with what it did. The relay dials pamird's
//! socket and serves the API on the connection, and the worker role is its
//! only client.
//!
//! The crate holds the schema, the code generated from it, and the checked
//! values both ends work with. A message is only a value's form on its way:
//! each end turns a message into its value as it takes it, by the value's own
//! constructor, and decides from the value. So neither end acts on a name it
//! did not parse. See `docs/reference/internals/relay-api.md`.

use http::Uri;
use pamir_grpc_transport::{Connection, LARGEST_MESSAGE};
use tokio::io::{AsyncRead, AsyncWrite};

mod error;
mod label;
mod machine;
mod namespace;
mod pod;
mod set;
mod status;

/// The relay API's schema: the `pamir.relay` package.
#[expect(
    clippy::allow_attributes_without_reason,
    reason = "tonic's generated code allows lints without one"
)]
pub mod schema {
    tonic::include_proto!("pamir.relay");
}

pub use error::ShapeError;
pub use label::{Caller, Label, Labels, Manager, Who};
pub use machine::{ConnectionLimits, Machine, OutputLimits, PortTarget, PublishedPort};
pub use namespace::{Namespace, NamespaceParts};
pub use pod::{Listener, ListenerForm, Netshim, Pod, PodListener, PodParts, Target, Upstream};
use schema::{
    relay_service_client::RelayServiceClient,
    relay_service_server::{RelayService, RelayServiceServer},
};
pub use status::{MachineAnswer, Reason, RunStatus, Status, Unbound};

/// The SHA-256 hash of the relay API's schema that this build has, its
/// comments among it. Two ends whose hashes differ exchange nothing. The
/// message that hands the relay the resolver's sockets carries it too.
pub const SCHEMA_HASH: [u8; 32] = include!(concat!(env!("OUT_DIR"), "/schema_hash.rs"));

/// The origin a request names. Nothing dials it: the connection is given.
const ORIGIN: &str = "http://relay";

/// Serves `service` on `connection`, as the relay does on the connection it
/// dialed, until the connection ends.
pub async fn serve<C, S>(connection: C, service: S) -> Result<(), hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: RelayService,
{
    let service = RelayServiceServer::new(service)
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE);
    pamir_grpc_transport::serve(connection, service).await
}

/// The client of the service that the relay serves at the far end of
/// `connection`.
pub fn client(connection: Connection) -> RelayServiceClient<Connection> {
    RelayServiceClient::with_origin(connection, Uri::from_static(ORIGIN))
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE)
}
