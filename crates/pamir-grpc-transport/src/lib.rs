//! The parts that Pamir's internal gRPC APIs share beneath their schemas: a
//! service served, and a client made, on a connection that is handed over, and
//! the mechanics of the `Sync` stream that keeps two ends in step.
//!
//! An API's own crate holds its schema and its generated code, and holds what
//! it serves and calls to [`LARGEST_MESSAGE`]. Nothing here opens a connection
//! or names a schema. See `docs/reference/internals/worker-api.md`.

use std::{
    error::Error,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use http::{Request, Response};
use hyper::{
    body::Incoming,
    client::conn::http2::{self as client_connection, SendRequest},
    rt::Executor,
    server::conn::http2 as server_connection,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    service::TowerToHyperService,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    select, spawn,
    sync::watch,
};
use tonic::body::Body;
use tower_service::Service;

pub mod outbox;
pub mod sync;

/// The largest message that either end of an internal API takes.
/// `pamir_records::limits` bounds every record, and `pamir-worker-api`'s test
/// `the_largest_records_fit` shows that the largest message of each API is
/// within this. It is kept near the largest of them, since pamird decodes what
/// the relay sends before it can check it, and a message of empty entries takes
/// about 28 times its length in memory.
pub const LARGEST_MESSAGE: usize = 5 * 1024 * 1024;

/// Serves `service`, the server that an API's schema generates, on
/// `connection` until the connection ends, the client's end closing it among
/// them. The connection's tasks run on the present runtime.
pub async fn serve<C, S>(connection: C, service: S) -> Result<(), hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service<Request<Incoming>, Response = Response<Body>> + Clone + Send + 'static,
    S::Error: Into<Box<dyn Error + Send + Sync>>,
    S::Future: Send + 'static,
{
    server_connection::Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(connection), TowerToHyperService::new(service))
        .await
}

/// Makes the client's end of `connection`, for the client that an API's
/// schema generates to call through. Tasks of the present runtime drive it,
/// until the far end closes it or the last clone of what this gives is
/// dropped. A call made after that fails with a status, and does not wait.
pub async fn client<C>(connection: C) -> Result<Connection, hyper::Error>
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (held, holding) = watch::channel(());
    let tasks = WhileHeld(holding);
    let (sender, driver) =
        client_connection::handshake(tasks.clone(), TokioIo::new(connection)).await?;
    let (driven, open) = watch::channel(());
    tasks.execute(async move {
        // The connection's end is seen by every call made after it, and by
        // `Connection::ended`, once the task drops its end of `open`.
        let _driven = driven;
        let _ = driver.await;
    });
    Ok(Connection {
        sender,
        driver: Arc::new(Driver { _held: held, open }),
    })
}

/// Runs the tasks of one connection, each until it ends or the connection's
/// [`Driver`] is dropped. hyper gives the socket to one task, and the body of
/// each request to another, which waits for as long as the far end takes
/// nothing more. Any of them left running would keep the socket open.
#[derive(Clone)]
struct WhileHeld(watch::Receiver<()>);

impl<F> Executor<F> for WhileHeld
where
    F: Future + Send + 'static,
{
    fn execute(&self, task: F) {
        let mut held = self.0.clone();
        spawn(async move {
            select! {
                _ = task => {}
                // Nothing is ever sent, so this resolves once the driver is
                // dropped.
                _ = held.changed() => {}
            }
        });
    }
}

/// One HTTP/2 connection to a service, as a generated client calls it. The
/// connection closes with the last clone, whatever the far end does, so
/// whoever holds one connection at a time ends an earlier one by dropping it.
#[derive(Clone, Debug)]
pub struct Connection {
    sender: SendRequest<Body>,
    driver: Arc<Driver>,
}

/// The hold on the tasks of a connection, which keeps them running.
#[derive(Debug)]
struct Driver {
    /// The tasks end once this is dropped.
    _held: watch::Sender<()>,
    /// Its sender is dropped once the connection has ended.
    open: watch::Receiver<()>,
}

impl Connection {
    /// Resolves once the connection has ended, which tells it from a stream
    /// that ended on a connection that stands.
    pub async fn ended(&self) {
        let mut open = self.driver.open.clone();
        while open.changed().await.is_ok() {}
    }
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
