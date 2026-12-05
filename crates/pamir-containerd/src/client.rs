//! The connection to containerd, and the handles that carry a program's
//! calls.
//!
//! containerd reads a call's namespace and its lease from two headers
//! (containerd's source, `pkg/namespaces/grpc.go` and `core/leases/grpc.go`).
//! A handle sets them on every call made through it, from values that have
//! passed `pamir-image-store`'s rules. No call names a namespace or a lease
//! that breaks those rules. The calls that name no namespace are made through
//! [`Containerd`] itself: the namespaces, the version, the plugins, and the
//! subscription to events.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    future::Future,
    io,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use http::{HeaderName, HeaderValue, Request, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::rt::TokioIo;
use pamir_image_store::{lease::LeaseId, namespace::ContainerdNamespace};
use prost::bytes::Bytes;
use tokio::{
    net::UnixStream,
    time::{Sleep, sleep},
};
use tonic::{
    Status,
    body::Body,
    transport::{Channel, Endpoint, Error as TransportError, Uri},
};
use tower_service::Service;

use crate::api::containerd::services::{
    containers::v1::containers_client::ContainersClient,
    content::v1::content_client::ContentClient, diff::v1::diff_client::DiffClient,
    events::v1::events_client::EventsClient, images::v1::images_client::ImagesClient,
    introspection::v1::introspection_client::IntrospectionClient,
    leases::v1::leases_client::LeasesClient, namespaces::v1::namespaces_client::NamespacesClient,
    snapshots::v1::snapshots_client::SnapshotsClient, tasks::v1::tasks_client::TasksClient,
    transfer::v1::transfer_client::TransferClient, version::v1::version_client::VersionClient,
};

/// The time a program's call has to be answered in full: two minutes. The
/// deadline ends a wait on a containerd that hangs, so it is long.
pub const DEADLINE: Duration = Duration::from_secs(120);

/// The most milliseconds the `grpc-timeout` header carries: eight digits.
const LONGEST_HEADER: u128 = 99_999_999;

/// The largest message containerd sends
/// (containerd's source, `defaults/defaults.go`). Every client takes
/// messages this large, so that tonic refuses none that containerd sent.
const LARGEST_MESSAGE: usize = 16 << 20;

/// The largest window HTTP/2 allows. The connection's window is opened this
/// far so that only a stream's own window holds a stream. With a smaller
/// one, a few streams nobody reads would hold up every other answer.
const CONNECTION_WINDOW: u32 = (1 << 31) - 1;

/// The header that carries a call's containerd namespace.
const NAMESPACE_HEADER: HeaderName = HeaderName::from_static("containerd-namespace");

/// The header that names the lease for a call's work.
const LEASE_HEADER: HeaderName = HeaderName::from_static("containerd-lease");

/// The header that carries a call's deadline to containerd.
const DEADLINE_HEADER_NAME: HeaderName = HeaderName::from_static("grpc-timeout");

/// A failure to open containerd's socket. The connection was never made, so
/// nothing was sent.
#[derive(Debug)]
pub(crate) struct NotThere(io::Error);

impl Display for NotThere {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "containerd's socket was not there: {}", self.0)
    }
}

impl Error for NotThere {}

/// Opens containerd's unix socket for tonic's channel.
#[derive(Clone)]
struct Connector(Arc<Path>);

impl Service<Uri> for Connector {
    type Response = TokioIo<UnixStream>;
    type Error = NotThere;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _address: Uri) -> Self::Future {
        let path = Arc::clone(&self.0);
        Box::pin(async move {
            UnixStream::connect(&path)
                .await
                .map(TokioIo::new)
                .map_err(NotThere)
        })
    }
}

/// Makes a header's value from text whose type admits only characters a
/// header may carry. An empty value stands in for one that could not be
/// made, and containerd refuses a call with it. The fallback is kept on
/// purpose, so that no type's rule changing can make a call panic.
fn header(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).unwrap_or(HeaderValue::from_static(""))
}

/// The channel that carries a generated client's calls. It sets the
/// call's namespace and lease, and holds the whole call to its deadline.
#[derive(Clone)]
pub struct Calls {
    channel: Channel,
    namespace: Option<HeaderValue>,
    lease: Option<HeaderValue>,
    deadline: Option<Duration>,
}

impl Service<Request<Body>> for Calls {
    type Response = Response<Answer>;
    type Error = TransportError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.channel.poll_ready(context)
    }

    fn call(&mut self, mut request: Request<Body>) -> Self::Future {
        let headers = request.headers_mut();
        if let Some(namespace) = &self.namespace {
            headers.insert(NAMESPACE_HEADER, namespace.clone());
        }
        if let Some(lease) = &self.lease {
            headers.insert(LEASE_HEADER, lease.clone());
        }
        // tonic reads the header too, and ends a wait for the start of an
        // answer with `Cancelled`. The timer here ends an answer that began
        // and then stopped, where tonic would wait for good, with
        // `DeadlineExceeded`. containerd ends a call itself when the
        // header's time has passed, and its reset reaches the client as
        // `Cancelled` where it comes before the timer.
        let deadline = self.deadline.map(|deadline| {
            let milliseconds = deadline.as_millis().min(LONGEST_HEADER);
            headers.insert(DEADLINE_HEADER_NAME, header(&format!("{milliseconds}m")));
            Box::pin(sleep(deadline))
        });
        let answer = self.channel.call(request);
        Box::pin(async move { Ok(answer.await?.map(|body| Answer { body, deadline })) })
    }
}

/// The body of containerd's answer to a call, held to the call's deadline.
pub struct Answer {
    body: Body,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl HttpBody for Answer {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        if let Some(deadline) = &mut self.deadline
            && deadline.as_mut().poll(context).is_ready()
        {
            return Poll::Ready(Some(Err(Status::deadline_exceeded(
                "containerd did not finish its answer before the deadline",
            ))));
        }
        Pin::new(&mut self.body).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A program's one connection to containerd.
///
/// Making one connects nothing. The first call connects, and a call made
/// after the connection broke connects again. A program that starts before
/// containerd, or outlives a restart of it, therefore keeps one of these for
/// its whole life.
#[derive(Clone)]
pub struct Containerd {
    channel: Channel,
    deadline: Duration,
}

impl Containerd {
    /// Makes the client of the containerd that listens at `socket`, with
    /// the time each call has to be answered in full: [`DEADLINE`] for a
    /// program. The client runs its connection as tasks of the present
    /// runtime, so it is made from inside the program's loop.
    pub fn new(socket: &Path, deadline: Duration) -> Containerd {
        // tonic asks for an address and never dials it: the connector opens
        // the socket.
        let channel = Endpoint::from_static("http://containerd")
            .initial_connection_window_size(CONNECTION_WINDOW)
            .connect_with_connector_lazy(Connector(Arc::from(socket)));
        Containerd { channel, deadline }
    }

    /// The calls that name no namespace.
    fn calls(&self, bounded: bool) -> Calls {
        Calls {
            channel: self.channel.clone(),
            namespace: None,
            lease: None,
            deadline: bounded.then_some(self.deadline),
        }
    }

    /// containerd's namespaces.
    pub fn namespaces(&self) -> NamespacesClient<Calls> {
        NamespacesClient::new(self.calls(true)).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// containerd's version.
    pub fn version(&self) -> VersionClient<Calls> {
        VersionClient::new(self.calls(true)).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// containerd's plugins and the values each exports.
    pub fn introspection(&self) -> IntrospectionClient<Calls> {
        IntrospectionClient::new(self.calls(true)).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The subscription to events. It hears every namespace, and it has no
    /// deadline, since a stream of events has no end.
    pub fn subscription(&self) -> EventsClient<Calls> {
        EventsClient::new(self.calls(false)).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The handle for calls in one containerd namespace.
    pub fn namespace(&self, namespace: &ContainerdNamespace) -> Namespaced {
        Namespaced {
            calls: Calls {
                namespace: Some(header(namespace.as_str())),
                ..self.calls(true)
            },
            deadline: self.deadline,
        }
    }
}

/// The calls a program makes in one containerd namespace, each held to the
/// client's deadline from its start to the end of its answer.
#[derive(Clone)]
pub struct Namespaced {
    calls: Calls,
    deadline: Duration,
}

impl Namespaced {
    /// The same calls, each putting what it makes under a lease.
    pub fn leased(&self, lease: &LeaseId) -> Namespaced {
        let mut leased = self.clone();
        leased.calls.lease = Some(header(lease.as_str()));
        leased
    }

    /// The time each call has to be answered in full.
    pub(crate) fn deadline(&self) -> Duration {
        self.deadline
    }

    /// The calls that can rightly take longer than the deadline, with none:
    /// applying a layer, a pull, and reading or writing a blob as a stream.
    pub fn without_deadline(&self) -> Unbounded {
        let mut calls = self.calls.clone();
        calls.deadline = None;
        Unbounded(calls)
    }

    /// The records of containers.
    pub fn containers(&self) -> ContainersClient<Calls> {
        ContainersClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// Tasks.
    pub fn tasks(&self) -> TasksClient<Calls> {
        TasksClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// Snapshots.
    pub fn snapshots(&self) -> SnapshotsClient<Calls> {
        SnapshotsClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// Leases.
    pub fn leases(&self) -> LeasesClient<Calls> {
        LeasesClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The content store, for a call that a deadline suits: a blob's record,
    /// its labels, and a small blob read whole.
    pub fn content(&self) -> ContentClient<Calls> {
        ContentClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// Image records.
    pub fn images(&self) -> ImagesClient<Calls> {
        ImagesClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The publishing of an event. An event names a namespace when it is
    /// published, and a subscription names none.
    pub fn events(&self) -> EventsClient<Calls> {
        EventsClient::new(self.calls.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }
}

/// The calls in one containerd namespace that have no deadline. A deadline
/// would cut any of them short, and only these handles make them.
#[derive(Clone)]
pub struct Unbounded(Calls);

impl Unbounded {
    /// The service that writes a layer out.
    pub fn diff(&self) -> DiffClient<Calls> {
        DiffClient::new(self.0.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The service that pulls an image from a registry.
    pub fn transfer(&self) -> TransferClient<Calls> {
        TransferClient::new(self.0.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }

    /// The content store, for reading or writing a blob as a stream.
    pub fn content(&self) -> ContentClient<Calls> {
        ContentClient::new(self.0.clone()).max_decoding_message_size(LARGEST_MESSAGE)
    }
}
