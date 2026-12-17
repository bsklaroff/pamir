//! The worker API, through which pamird's control role manages a worker. The
//! worker role serves it, and the control role is its only client. On one
//! machine pamird joins its roles by an in-memory pipe, and on several a
//! connection between machines would take the pipe's place, so the crate
//! serves the service on any connection that reads and writes, and makes a
//! client of one. See `docs/reference/internals/worker-api.md`.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use http::{Request, Response, Uri};
use hyper::{
    body::Incoming,
    client::conn::http2::{self as client_connection, SendRequest},
    server::conn::http2 as server_connection,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    service::TowerToHyperService,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    spawn,
};
use tonic::body::Body;
use tower_service::Service;

pub mod outbox;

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

/// The revision of the worker API this build speaks. It rises whenever
/// something is added that a peer must not ignore. Both roles of one pamird
/// speak the same one, and the control role goes no further with a worker
/// that speaks another.
pub const REVISION: u32 = 1;

/// The largest message either end takes. `pamir_records::limits` bounds every
/// record, and the test `the_largest_records_fit` shows that the largest
/// message it allows is well within this.
pub const LARGEST_MESSAGE: usize = 16 * 1024 * 1024;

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
    server_connection::Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(connection), TowerToHyperService::new(service))
        .await
}

/// Makes a client of the service served on `connection`. The connection is
/// driven by a task of the present runtime, which ends when the connection
/// does. A call made after that fails with a status, and does not wait.
pub async fn client<C>(connection: C) -> Result<WorkerServiceClient<Connection>, hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sender, driver) =
        client_connection::handshake(TokioExecutor::new(), TokioIo::new(connection)).await?;
    spawn(async move {
        // The connection's end is seen by every call made after it.
        let _ = driver.await;
    });
    Ok(
        WorkerServiceClient::with_origin(Connection { sender }, Uri::from_static(ORIGIN))
            .max_decoding_message_size(LARGEST_MESSAGE)
            .max_encoding_message_size(LARGEST_MESSAGE),
    )
}

/// One HTTP/2 connection to a worker, as the generated client calls it.
#[derive(Clone, Debug)]
pub struct Connection {
    sender: SendRequest<Body>,
}

impl Service<Request<Body>> for Connection {
    type Response = Response<Incoming>;
    type Error = hyper::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Incoming>, hyper::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), hyper::Error>> {
        self.sender.poll_ready(context)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        Box::pin(self.sender.send_request(request))
    }
}
