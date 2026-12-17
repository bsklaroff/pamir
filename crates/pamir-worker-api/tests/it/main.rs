//! Integration tests of `pamir-worker-api`: the generated service served on
//! an in-memory pipe and called through the generated client, the pattern
//! every test of the worker API follows.

use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_worker_api::{
    REVISION, client,
    schema::{
        GetWorkerRequest, GetWorkerResponse, ListPodRunsRequest, ListPodRunsResponse, SyncRequest,
        SyncResponse, worker_service_server::WorkerService,
    },
    serve,
};
use tokio::{io::duplex, spawn, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

mod largest;
mod outbox;
mod simulation;

/// A worker that answers `GetWorker` with its release, and serves nothing
/// else.
struct Answering;

#[tonic::async_trait]
impl WorkerService for Answering {
    async fn get_worker(
        &self,
        request: Request<GetWorkerRequest>,
    ) -> Result<Response<GetWorkerResponse>, Status> {
        let asked = request.into_inner();
        Ok(Response::new(GetWorkerResponse {
            release: format!("worker, asked by {}", asked.release),
            revision: REVISION,
            ..GetWorkerResponse::default()
        }))
    }

    type SyncStream = ReceiverStream<Result<SyncResponse, Status>>;

    async fn sync(
        &self,
        _request: Request<Streaming<SyncRequest>>,
    ) -> Result<Response<Self::SyncStream>, Status> {
        Err(Status::unimplemented("not served here"))
    }

    type ListPodRunsStream = ReceiverStream<Result<ListPodRunsResponse, Status>>;

    async fn list_pod_runs(
        &self,
        _request: Request<ListPodRunsRequest>,
    ) -> Result<Response<Self::ListPodRunsStream>, Status> {
        let (_, runs) = mpsc::channel(1);
        Ok(Response::new(ReceiverStream::new(runs)))
    }
}

/// A call answers across the pipe, a call and an answer of several MiB among
/// them, and a call made once the server's end of the pipe is dropped ends with
/// a status and does not wait.
#[tokio::test(flavor = "current_thread")]
async fn serves_on_a_pipe() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let (control_end, worker_end) = duplex(64 * 1024);
    let server = spawn(serve(worker_end, Answering));
    let mut worker = client(control_end).await?;
    let answer = worker
        .get_worker(GetWorkerRequest {
            release: "control".to_owned(),
            revision: REVISION,
        })
        .await?
        .into_inner();
    writeln!(
        seen,
        "answered: {} at revision {}",
        answer.release, answer.revision
    )?;
    // tonic takes messages of up to 4 MiB by default.
    let large = worker
        .get_worker(GetWorkerRequest {
            release: "x".repeat(5 * 1024 * 1024),
            revision: REVISION,
        })
        .await?
        .into_inner();
    writeln!(
        seen,
        "answered a call of 5 MiB with {} bytes",
        large.release.len()
    )?;
    server.abort();
    let _ = server.await;
    let after = worker
        .get_worker(GetWorkerRequest {
            release: "control".to_owned(),
            revision: REVISION,
        })
        .await;
    writeln!(
        seen,
        "after the server's end dropped: {:?}",
        after.map(|_| ()).map_err(|status| status.code())
    )?;
    assert_snapshot!(seen, @"
    answered: worker, asked by control at revision 1
    answered a call of 5 MiB with 5242897 bytes
    after the server's end dropped: Err(Unknown)
    ");
    Ok(())
}
