//! containerd's events: the ones its services publish, and the ones a
//! caller publishes.

use std::pin::Pin;

use pamir_containerd::api::containerd::{
    services::events::v1::{
        ForwardRequest, PublishRequest, SubscribeRequest, events_server::Events,
    },
    types::Envelope,
};
use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt, once, wrappers::UnboundedReceiverStream};
use tonic::{Code, Request, Response, Status, async_trait};

use super::Service;
use crate::{
    filter::Filters,
    state::{identifier, unserved},
};

#[async_trait]
impl Events for Service {
    /// Publishes a caller's event, of whatever type. containerd asks only
    /// that the call name a namespace and that the topic be parts joined by
    /// `/`, each an identifier (containerd's source,
    /// `core/events/exchange/exchange.go`).
    async fn publish(&self, request: Request<PublishRequest>) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let request = request.into_inner();
        let topic = &request.topic;
        let well_formed = topic
            .strip_prefix('/')
            .is_some_and(|parts| parts.split('/').all(|part| identifier(part).is_ok()));
        if !well_formed {
            return Err(Status::invalid_argument(format!(
                "topic {topic} is not identifiers each after a `/`"
            )));
        }
        let event = request
            .event
            .ok_or_else(|| Status::unimplemented("the fake publishes no event without a body"))?;
        self.0.lock().publish(namespace, &request.topic, event);
        Ok(Response::new(()))
    }

    async fn forward(&self, _request: Request<ForwardRequest>) -> Result<Response<()>, Status> {
        unserved()
    }

    type SubscribeStream = Pin<Box<dyn Stream<Item = Result<Envelope, Status>> + Send>>;

    /// Follows events. The call is answered only when the first event is
    /// sent, as containerd answers it. A caller that waits for the answer
    /// before it does anything else waits for something to change.
    /// containerd's events service reports a filter it cannot parse as a
    /// plain error, so the code is unknown.
    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        self.0.enter(&request);
        let filters =
            Filters::parse(&request.into_inner().filters, &["topic"]).map_err(|status| {
                if status.code() == Code::InvalidArgument {
                    Status::unknown(status.message())
                } else {
                    status
                }
            })?;
        let (events, mut received) = mpsc::unbounded_channel();
        self.0.lock().subscribe(filters, events);
        let first = received
            .recv()
            .await
            .ok_or_else(|| Status::unavailable("containerd ended"))?;
        let stream = once(first)
            .chain(UnboundedReceiverStream::new(received))
            .map(Ok);
        Ok(Response::new(Box::pin(stream)))
    }
}
