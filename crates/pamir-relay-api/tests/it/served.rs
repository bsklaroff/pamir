//! The relay API over a unix socket, with the test at both ends.

use std::{error::Error, fmt::Write};

use http::Uri;
use insta::assert_snapshot;
use pamir_grpc_transport::{
    LARGEST_MESSAGE,
    sync::{Handed, Handoff},
};
use pamir_relay_api::{
    SCHEMA_HASH, client,
    schema::{
        Failed, GetRelayRequest, GetRelayResponse, PodRemoved, RunStatus, SyncRequest,
        SyncResponse,
        relay_service_client::RelayServiceClient,
        relay_service_server::{RelayService, RelayServiceServer},
        run_status, sync_request, sync_response,
    },
    serve,
};
use tempfile::tempdir;
use tokio::{
    net::{UnixListener, UnixStream},
    spawn,
    sync::mpsc,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

/// A relay that hands each sync stream over to the test.
struct Relay(Handoff<Streaming<SyncRequest>, SyncResponse>);

#[tonic::async_trait]
impl RelayService for Relay {
    async fn get_relay(
        &self,
        request: Request<GetRelayRequest>,
    ) -> Result<Response<GetRelayResponse>, Status> {
        Ok(Response::new(GetRelayResponse {
            release: format!("relay, asked by {}", request.into_inner().release),
            schema_hash: SCHEMA_HASH.to_vec(),
        }))
    }

    type SyncStream = ReceiverStream<Result<SyncResponse, Status>>;

    async fn sync(
        &self,
        request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        self.0.hand(request.into_inner()).map(Response::new)
    }
}

/// The two ends of one connection to a socket of the test's: the one that
/// dialed, and the one that accepted.
async fn connected() -> Result<(UnixStream, UnixStream), Box<dyn Error>> {
    let directory = tempdir()?;
    let path = directory.path().join("relay-api.sock");
    let listener = UnixListener::bind(&path)?;
    let dialed = UnixStream::connect(&path).await?;
    let (accepted, _) = listener.accept().await?;
    Ok((dialed, accepted))
}

fn removed(name: String) -> SyncRequest {
    SyncRequest {
        statement: Some(sync_request::Statement::PodRemoved(PodRemoved {
            namespace: "shop".to_owned(),
            name,
        })),
    }
}

fn failed(reason: String) -> SyncResponse {
    SyncResponse {
        statement: Some(sync_response::Statement::RunStatus(RunStatus {
            run_number: 1,
            state: Some(run_status::State::Failed(Failed { reason })),
        })),
    }
}

/// The end that dials serves, and the end that accepts calls: the first call,
/// and then a message each way on a stream.
#[tokio::test(flavor = "current_thread")]
async fn serves_on_the_connection_it_dialed() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let (dialed, accepted) = connected().await?;
    let (handoff, mut streams) = Handoff::new();
    spawn(serve(dialed, Relay(handoff)));
    let mut pamird = client(pamir_grpc_transport::client(accepted).await?);
    let known = pamird
        .get_relay(GetRelayRequest {
            release: "pamird".to_owned(),
            schema_hash: SCHEMA_HASH.to_vec(),
        })
        .await?
        .into_inner();
    writeln!(
        seen,
        "{}, of the same schema: {}",
        known.release,
        known.schema_hash == SCHEMA_HASH
    )?;
    let (requests, sent) = mpsc::channel(1);
    let mut statuses = pamird.sync(ReceiverStream::new(sent)).await?.into_inner();
    let Handed {
        mut incoming,
        outgoing,
    } = streams.recv().await.ok_or("no stream was opened")?;
    requests.send(removed("checkout".to_owned())).await?;
    writeln!(seen, "the relay read {:?}", incoming.message().await?)?;
    outgoing.send(Ok(failed("no directory".to_owned()))).await?;
    writeln!(seen, "pamird read {:?}", statuses.message().await?)?;
    assert_snapshot!(seen, @r#"
    relay, asked by pamird, of the same schema: true
    the relay read Some(SyncRequest { statement: Some(PodRemoved(PodRemoved { namespace: "shop", name: "checkout" })) })
    pamird read Some(SyncResponse { statement: Some(RunStatus(RunStatus { run_number: 1, state: Some(Failed(Failed { reason: "no directory" })) })) })
    "#);
    Ok(())
}

/// Each end refuses a message past the largest as it receives it, from a far
/// end that holds itself to no limit.
#[tokio::test(flavor = "current_thread")]
async fn refuses_a_message_past_the_largest() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let large = || "x".repeat(LARGEST_MESSAGE);

    let (dialed, accepted) = connected().await?;
    let (handoff, mut streams) = Handoff::new();
    spawn(pamir_grpc_transport::serve(
        dialed,
        RelayServiceServer::new(Relay(handoff)),
    ));
    let mut pamird = client(pamir_grpc_transport::client(accepted).await?);
    let (_requests, sent) = mpsc::channel(1);
    let mut statuses = pamird.sync(ReceiverStream::new(sent)).await?.into_inner();
    let Handed { outgoing, .. } = streams.recv().await.ok_or("no stream was opened")?;
    outgoing.send(Ok(failed(large()))).await?;
    let refused = statuses.message().await.err().ok_or("pamird took it")?;
    writeln!(seen, "pamird: {}", refused.message())?;

    let (dialed, accepted) = connected().await?;
    let (handoff, mut streams) = Handoff::new();
    spawn(serve(dialed, Relay(handoff)));
    let mut pamird = RelayServiceClient::with_origin(
        pamir_grpc_transport::client(accepted).await?,
        Uri::from_static("http://relay"),
    );
    let (requests, sent) = mpsc::channel(1);
    let _statuses = pamird.sync(ReceiverStream::new(sent)).await?;
    let Handed { mut incoming, .. } = streams.recv().await.ok_or("no stream was opened")?;
    requests.send(removed(large())).await?;
    let refused = incoming.message().await.err().ok_or("the relay took it")?;
    writeln!(seen, "the relay: {}", refused.message())?;
    assert_snapshot!(seen, @"
    pamird: Error, decoded message length too large: found 5242897 bytes, the limit is: 5242880 bytes
    the relay: Error, decoded message length too large: found 5242896 bytes, the limit is: 5242880 bytes
    ");
    Ok(())
}
