//! A gRPC proxy between the client under test and containerd, for the
//! faults a test sets.
//!
//! The proxy forwards every call to containerd's socket, and passes the
//! answer back as it comes. A test can set three things on it, by the
//! call's method, written as `Images/List`, as Envoy's fault filter sets
//! them by route:
//!
//! - It holds every call of a method, unsent, until the test lets the
//!   method go.
//! - It refuses the next call of a method with a status, and sends nothing.
//! - It answers the next call of a method with the start of a message
//!   longer than any client takes, and sends nothing.
//!
//! It records each call, with its namespace and lease, and each event it
//! passes back on a subscription. It counts the subscriptions to events
//! that their callers still hold. A test runs the same way against the fake
//! and against a real containerd, since the proxy makes the faults.

use std::{
    collections::BTreeSet,
    fs::remove_file,
    io,
    mem::take,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Error as HyperError, HeaderMap, Request, Response,
    body::{Body, Frame, Incoming, SizeHint},
    client::conn::http2::{self as client, SendRequest},
    header::HeaderValue,
    server::conn::http2 as server,
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use pamir_containerd::api::containerd::types::Envelope;
use prost::{Message, bytes::Bytes};
use tokio::{
    net::{UnixListener, UnixStream},
    select, spawn,
    sync::watch,
    task::{JoinHandle, JoinSet},
};
use tonic::{Code, Status};

/// The largest window HTTP/2 allows, for the proxy's connections on both
/// sides. The client under test opens its connection's window as far, so
/// that a stream nobody reads holds up no other. The proxy must not hold
/// them up instead, neither answers nor calls.
const CONNECTION_WINDOW: u32 = (1 << 31) - 1;

/// The body of an answer the proxy passes back or makes.
type Answer = BoxBody<Bytes, HyperError>;

/// One call the proxy received.
#[derive(Clone)]
pub(crate) struct Called {
    /// The call's service and method, as `Images/Create`.
    pub(crate) method: String,
    /// The containerd namespace the call named in its header.
    pub(crate) namespace: Option<String>,
    /// The lease the call named in its header.
    pub(crate) lease: Option<String>,
}

/// A fault a test asked one call to meet.
struct Refusal {
    method: String,
    fault: Fault,
}

enum Fault {
    /// A status, with no answer before it.
    Status(Code, String),
    /// The header of a message longer than any client takes.
    TooLong,
}

/// The state the proxy's connections share.
struct Shared {
    /// The methods a test is holding.
    held: watch::Sender<BTreeSet<String>>,
    refusals: Mutex<Vec<Refusal>>,
    calls: Mutex<Vec<Called>>,
    events: Mutex<Vec<Envelope>>,
    subscribers: AtomicUsize,
    connections: Mutex<JoinSet<()>>,
}

/// A proxy that listens on one socket and forwards to another.
///
/// The tasks of its listener and its connections end when it stops.
pub(crate) struct Proxy {
    socket: PathBuf,
    upstream: PathBuf,
    shared: Arc<Shared>,
    listener: Option<JoinHandle<()>>,
}

impl Proxy {
    /// Starts a proxy that listens on `socket` and forwards to `upstream`.
    pub(crate) fn start(socket: &Path, upstream: &Path) -> io::Result<Proxy> {
        let mut proxy = Proxy {
            socket: socket.to_owned(),
            upstream: upstream.to_owned(),
            shared: Arc::new(Shared {
                held: watch::Sender::new(BTreeSet::new()),
                refusals: Mutex::default(),
                calls: Mutex::default(),
                events: Mutex::default(),
                subscribers: AtomicUsize::new(0),
                connections: Mutex::default(),
            }),
            listener: None,
        };
        proxy.listen()?;
        Ok(proxy)
    }

    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    /// Stops listening and closes every connection, as a containerd that
    /// ends does.
    pub(crate) async fn stop(&mut self) -> io::Result<()> {
        if let Some(listener) = self.listener.take() {
            listener.abort();
            // The listener closes once its task is gone.
            let _ = listener.await;
        }
        let mut connections = take(&mut *lock(&self.shared.connections));
        connections.shutdown().await;
        remove_file(&self.socket)
    }

    /// Holds every call of a method until [`Proxy::release`] lets it go.
    pub(crate) fn hang(&self, method: &str) {
        self.shared.held.send_modify(|held| {
            held.insert(method.to_owned());
        });
    }

    /// Lets the held calls of a method go on to containerd.
    pub(crate) fn release(&self, method: &str) {
        self.shared.held.send_modify(|held| {
            held.remove(method);
        });
    }

    /// Refuses the next call of a method with a status, and sends it
    /// nothing.
    pub(crate) fn fail_once(&self, method: &str, code: Code, message: &str) {
        lock(&self.shared.refusals).push(Refusal {
            method: method.to_owned(),
            fault: Fault::Status(code, message.to_owned()),
        });
    }

    /// Answers the next call of a method with the header of a message as
    /// long as gRPC allows, and sends the call nothing. Any client refuses
    /// such a message before it reads more.
    pub(crate) fn answer_too_long_once(&self, method: &str) {
        lock(&self.shared.refusals).push(Refusal {
            method: method.to_owned(),
            fault: Fault::TooLong,
        });
    }

    /// The calls the proxy has received, in order.
    pub(crate) fn calls(&self) -> Vec<Called> {
        lock(&self.shared.calls).clone()
    }

    /// The events the proxy has passed back on subscriptions, in order.
    pub(crate) fn events(&self) -> Vec<Envelope> {
        lock(&self.shared.events).clone()
    }

    /// Counts the subscriptions to events whose callers still hold them.
    pub(crate) fn subscribers(&self) -> usize {
        self.shared.subscribers.load(Ordering::SeqCst)
    }

    /// Listens on the proxy's socket: as it starts, and again after a stop.
    pub(crate) fn listen(&mut self) -> io::Result<()> {
        let listener = UnixListener::bind(&self.socket)?;
        let upstream = self.upstream.clone();
        let shared = Arc::clone(&self.shared);
        self.listener = Some(spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut connections = lock(&shared.connections);
                // A connection that ended is let go here.
                while connections.try_join_next().is_some() {}
                connections.spawn(connection(stream, upstream.clone(), Arc::clone(&shared)));
            }
        }));
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serves one of the client's connections, over a connection of its own to
/// containerd. When either connection ends, so does the other.
async fn connection(stream: UnixStream, upstream: PathBuf, shared: Arc<Shared>) {
    let Ok(upstream) = UnixStream::connect(&upstream).await else {
        return;
    };
    let Ok((sender, driver)) = client::Builder::new(TokioExecutor::new())
        .initial_connection_window_size(CONNECTION_WINDOW)
        .handshake(TokioIo::new(upstream))
        .await
    else {
        return;
    };
    let service = service_fn(move |request| forward(request, sender.clone(), Arc::clone(&shared)));
    let serving = server::Builder::new(TokioExecutor::new())
        .initial_connection_window_size(CONNECTION_WINDOW)
        .serve_connection(TokioIo::new(stream), service);
    // Each connection ends with an error or with none, and the proxy has
    // nothing to report of it.
    select! {
        _ = driver => {}
        _ = serving => {}
    }
}

/// The method a call's path names, as `Images/List` for
/// `/containerd.services.images.v1.Images/List`.
fn method(path: &str) -> String {
    let (service, method) = path
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or((path, ""));
    let service = service.rsplit('.').next().unwrap_or(service);
    format!("{service}/{method}")
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Forwards one call, unless a test asked to refuse it, once a test no
/// longer holds its method.
async fn forward(
    request: Request<Incoming>,
    mut sender: SendRequest<Incoming>,
    shared: Arc<Shared>,
) -> Result<Response<Answer>, HyperError> {
    let method = method(request.uri().path());
    lock(&shared.calls).push(Called {
        method: method.clone(),
        namespace: header(request.headers(), "containerd-namespace"),
        lease: header(request.headers(), "containerd-lease"),
    });
    let refusal = {
        let mut refusals = lock(&shared.refusals);
        refusals
            .iter()
            .position(|refusal| refusal.method == method)
            .map(|place| refusals.remove(place))
    };
    match refusal.map(|refusal| refusal.fault) {
        Some(Fault::Status(code, message)) => return Ok(Status::new(code, message).into_http()),
        Some(Fault::TooLong) => {
            // A message's header is a byte that says it is not compressed,
            // and its length.
            let mut header = vec![0];
            header.extend_from_slice(&u32::MAX.to_be_bytes());
            let body = Full::new(Bytes::from(header))
                .map_err(|never| match never {})
                .boxed();
            let mut answer = Response::new(body);
            answer
                .headers_mut()
                .insert("content-type", HeaderValue::from_static("application/grpc"));
            return Ok(answer);
        }
        None => {}
    }
    // A subscription is counted from the time the proxy has it until its
    // caller lets it go. containerd answers one only with its first event.
    let subscription = (method == "Events/Subscribe").then(|| Subscription::new(&shared));
    let mut held = shared.held.subscribe();
    while held.borrow_and_update().contains(&method) {
        if held.changed().await.is_err() {
            break;
        }
    }
    sender.ready().await?;
    let (parts, body) = sender.send_request(request).await?.into_parts();
    let body = match subscription {
        Some(subscription) => Counted {
            body,
            subscription,
            received: Vec::new(),
        }
        .boxed(),
        None => body.boxed(),
    };
    Ok(Response::from_parts(parts, body))
}

/// A subscription the proxy holds, counted until it goes.
struct Subscription(Arc<Shared>);

impl Subscription {
    fn new(shared: &Arc<Shared>) -> Subscription {
        shared.subscribers.fetch_add(1, Ordering::SeqCst);
        Subscription(Arc::clone(shared))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.subscribers.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The body of a subscription's answer. The proxy records each event in it,
/// and drops it when the caller resets the stream or the stream ends, and
/// the subscription with it.
struct Counted {
    body: Incoming,
    subscription: Subscription,
    /// The bytes of a message whose end has not come yet.
    received: Vec<u8>,
}

impl Counted {
    /// Records each whole message received. A message is a byte that says
    /// whether it is compressed, its length, and its bytes.
    fn record(&mut self) {
        while let Some(&[_, first, second, third, fourth]) = self.received.get(..5)
            && let Ok(length) = usize::try_from(u32::from_be_bytes([first, second, third, fourth]))
            && self.received.len() >= 5 + length
        {
            let message: Vec<u8> = self.received.drain(..5 + length).skip(5).collect();
            if let Ok(event) = Envelope::decode(message.as_slice()) {
                lock(&self.subscription.0.events).push(event);
            }
        }
    }
}

impl Body for Counted {
    type Data = Bytes;
    type Error = HyperError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, HyperError>>> {
        let counted = self.get_mut();
        let polled = Pin::new(&mut counted.body).poll_frame(context);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            counted.received.extend_from_slice(data);
            counted.record();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
