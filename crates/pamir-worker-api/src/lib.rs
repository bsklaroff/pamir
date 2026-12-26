//! The worker API, through which pamird's control role manages a worker. The
//! worker role serves it, and the control role is its only client. On the
//! control node pamird joins its roles by an in-memory pipe, and a connection
//! to another node would take the pipe's place, so the crate serves the service
//! on anything that reads and writes bytes. See
//! `docs/reference/internals/worker-api.md`.

use http::Uri;
use pamir_grpc_transport::{Connection, LARGEST_MESSAGE};
use tokio::io::{AsyncRead, AsyncWrite};

/// The worker API's schema: the `pamir.worker` package.
#[expect(
    clippy::allow_attributes_without_reason,
    clippy::large_enum_variant,
    reason = "tonic's generated code allows lints without one, and a statement on `Sync` is \
              moved once"
)]
pub mod schema {
    tonic::include_proto!("pamir.worker");
}

use schema::{
    worker_service_client::WorkerServiceClient,
    worker_service_server::{WorkerService, WorkerServiceServer},
};

/// The SHA-256 hash of the worker API's schema that this build has, with what
/// it imports of the records' schema and its comments. The control role goes no
/// further with a worker whose hash differs.
pub const SCHEMA_HASH: [u8; 32] = include!(concat!(env!("OUT_DIR"), "/schema_hash.rs"));

/// The origin a request names. Nothing dials it: the connection is given.
const ORIGIN: &str = "http://worker";

/// Serves `service` on `connection` until the connection ends, the client's
/// end closing it among them. The connection's tasks run on the present
/// runtime.
pub async fn serve<C, S>(connection: C, service: S) -> Result<(), hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: WorkerService,
{
    let service = WorkerServiceServer::new(service)
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE);
    pamir_grpc_transport::serve(connection, service).await
}

/// The client of the service that the worker role serves at the far end of
/// `connection`. A call made after the connection ends fails with a status, and
/// does not wait.
pub fn client(connection: Connection) -> WorkerServiceClient<Connection> {
    WorkerServiceClient::with_origin(connection, Uri::from_static(ORIGIN))
        .max_decoding_message_size(LARGEST_MESSAGE)
        .max_encoding_message_size(LARGEST_MESSAGE)
}
