//! A connection as its client's end holds it.

use std::{
    convert::Infallible,
    error::Error,
    pin::Pin,
    task::{Context, Poll},
};

use http::{Request, Response};
use hyper::{
    body::{Body as HttpBody, Bytes, Frame, Incoming},
    server::conn::http2::Builder,
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use pamir_grpc_transport::client;
use tokio::{io::duplex, spawn, sync::mpsc};
use tonic::body::Body;
use tower_service::Service;

/// A body that never ends: one that always has more to say, or one that says
/// nothing.
enum Endless {
    Talking,
    Silent,
}

impl HttpBody for Endless {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match *self {
            Endless::Talking => Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&[0; 1024]))))),
            Endless::Silent => Poll::Pending,
        }
    }
}

/// A connection closes with the last of its clones, though a stream is open on
/// it whose far end takes no more of what it is sent. Were the connection to
/// stay open, its far end would go on, and the test would run out of time.
#[tokio::test(flavor = "current_thread")]
async fn closes_with_its_last_clone() -> Result<(), Box<dyn Error>> {
    let (near, far) = duplex(64 * 1024);
    let (requested, mut requests) = mpsc::unbounded_channel();
    let serving = spawn(async move {
        let _ = Builder::new(TokioExecutor::new())
            .initial_stream_window_size(16)
            .serve_connection(
                TokioIo::new(far),
                service_fn(move |request: Request<Incoming>| {
                    // The body is held, and not read.
                    let _ = requested.send(request);
                    async { Ok::<_, Infallible>(Response::new(Body::new(Endless::Silent))) }
                }),
            )
            .await;
    });
    let mut connection = client(near).await?;
    let mut clone = connection.clone();
    let request = Request::post("http://far/call").body(Body::new(Endless::Talking))?;
    let response = connection.call(request).await?;
    let _held = requests.recv().await.ok_or("no request came")?;
    drop(response);
    drop(connection);
    // The connection stands while a clone is held, so another call is answered.
    let request = Request::post("http://far/call").body(Body::new(Endless::Talking))?;
    let response = clone.call(request).await?;
    let _held_too = requests.recv().await.ok_or("no request came")?;
    drop(response);
    drop(clone);
    serving.await?;
    Ok(())
}
