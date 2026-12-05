//! containerd's content store: blobs by digest, and uploads by reference.
//! The bytes of a blob are stored once for every namespace, and each
//! namespace keeps which blobs it holds, as containerd does with its usual
//! setting (`content_sharing_policy = "shared"`). Its answers follow
//! containerd's source, `core/metadata/content.go` and
//! `plugins/services/content/contentserver`. See
//! `docs/reference/internals/containerd.md`.

use std::pin::Pin;

use pamir_containerd::api::containerd::services::content::v1::{
    AbortRequest, DeleteContentRequest, Info, InfoRequest, InfoResponse, ListContentRequest,
    ListContentResponse, ListStatusesRequest, ListStatusesResponse, ReadContentRequest,
    ReadContentResponse, Status as UploadStatus, StatusRequest, StatusResponse, UpdateRequest,
    UpdateResponse, WriteAction, WriteContentRequest, WriteContentResponse,
    content_server::Content,
};
use pamir_image_store::{
    lease::{CONTENT_RESOURCE, INGEST_RESOURCE},
    record::{Algorithm, Digest},
};
use prost::bytes::Bytes;
use prost_types::{FieldMask, Timestamp};
use sha2::Digest as _;
use tokio::{spawn, sync::mpsc};
use tokio_stream::{Stream, iter, wrappers::ReceiverStream};
use tonic::{Request, Response, Status, Streaming, async_trait};

use super::{Service, valid_digest};
use crate::state::{Called, Held, Labels, State, Upload, labels, size, stored, unserved};

/// The most bytes one message of a read carries. containerd sets the limit
/// (containerd's source, `plugins/services/content/contentserver`).
const READ_CHUNK: usize = 1 << 20;

fn not_found(digest: &str) -> Status {
    Status::not_found(format!("content digest {digest}: not found"))
}

fn no_upload(reference: &str) -> Status {
    Status::not_found(format!("reference {reference}: not found"))
}

/// The bytes an upload has reached.
fn offset(upload: &Upload) -> i64 {
    match &upload.shared {
        Some((_, size)) => *size,
        None => size(upload.data.len()),
    }
}

/// The digest of the bytes an upload holds. containerd hashes an upload's
/// bytes with SHA-256 as they come, and so does the fake.
fn upload_digest(upload: &Upload) -> String {
    match &upload.shared {
        Some((digest, _)) => digest.clone(),
        None => {
            let hash = upload.digester.clone().finalize();
            let hexadecimal: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("sha256:{hexadecimal}")
        }
    }
}

/// Applies an update to a blob's labels as containerd's content store does,
/// for a mask of paths `labels.<key>`. Each sets that one label, and an
/// empty value removes it.
fn update_labels(
    held: &Labels,
    update: &Labels,
    mask: Option<&FieldMask>,
) -> Result<Labels, Status> {
    let paths = mask.map(|mask| mask.paths.as_slice()).unwrap_or_default();
    if paths.is_empty() {
        return Err(Status::unimplemented(
            "the fake updates a blob's labels by key alone",
        ));
    }
    let mut labels = held.clone();
    for path in paths {
        let key = path.strip_prefix("labels.").ok_or_else(|| {
            Status::unimplemented("the fake updates a blob's labels by key alone")
        })?;
        labels.insert(key.to_owned(), update.get(key).cloned().unwrap_or_default());
    }
    Ok(labels)
}

#[async_trait]
impl Content for Service {
    async fn info(&self, request: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        let called = self.0.enter(&request);
        let digest = request.into_inner().digest;
        if !valid_digest(&digest) {
            return Err(Status::invalid_argument(format!(
                "digest {digest} is invalid"
            )));
        }
        let state = self.0.lock();
        let held = state
            .namespace(called.namespace()?)
            .and_then(|namespace| namespace.content.get(&digest))
            .ok_or_else(|| not_found(&digest))?;
        Ok(Response::new(InfoResponse {
            info: Some(info(&state, &digest, held)),
        }))
    }

    async fn update(
        &self,
        request: Request<UpdateRequest>,
    ) -> Result<Response<UpdateResponse>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        let update = request.info.unwrap_or_default();
        if !valid_digest(&update.digest) {
            return Err(Status::invalid_argument(format!(
                "digest {} is invalid",
                update.digest
            )));
        }
        let namespace = called.namespace()?;
        let mut state = self.0.lock();
        let now = state.now();
        let held = state
            .namespaces
            .get_mut(namespace)
            .and_then(|namespace| namespace.content.get_mut(&update.digest))
            .ok_or_else(|| not_found(&update.digest))?;
        let labels_after =
            update_labels(&held.labels, &update.labels, request.update_mask.as_ref())?;
        labels("info", &labels_after)?;
        held.labels = stored(&labels_after);
        held.updated_at = now;
        let held = held.clone();
        Ok(Response::new(UpdateResponse {
            info: Some(info(&state, &update.digest, &held)),
        }))
    }

    type ListStream = Pin<Box<dyn Stream<Item = Result<ListContentResponse, Status>> + Send>>;

    async fn list(
        &self,
        _request: Request<ListContentRequest>,
    ) -> Result<Response<Self::ListStream>, Status> {
        unserved()
    }

    async fn delete(
        &self,
        _request: Request<DeleteContentRequest>,
    ) -> Result<Response<()>, Status> {
        unserved()
    }

    type ReadStream = Pin<Box<dyn Stream<Item = Result<ReadContentResponse, Status>> + Send>>;

    /// Reads a blob from an offset, at most 1 MiB to a message. A message's
    /// offset counts from the place the read began, and not from the blob's
    /// start.
    async fn read(
        &self,
        request: Request<ReadContentRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        if !valid_digest(&request.digest) {
            return Err(Status::invalid_argument(format!(
                "digest {} is invalid",
                request.digest
            )));
        }
        let state = self.0.lock();
        let held = state
            .namespace(called.namespace()?)
            .is_some_and(|namespace| namespace.content.contains_key(&request.digest));
        let blob = state
            .blobs
            .get(&request.digest)
            .filter(|_| held)
            .ok_or_else(|| not_found(&request.digest))?;
        let start = usize::try_from(request.offset).unwrap_or(0);
        if start > blob.len() {
            return Err(Status::out_of_range(format!(
                "read past object length {} bytes",
                blob.len()
            )));
        }
        let length = match usize::try_from(request.size) {
            Ok(0) | Err(_) => blob.len() - start,
            Ok(length) => length.min(blob.len() - start),
        };
        let wanted = blob.slice(start..start + length);
        let chunks: Vec<_> = (0..length)
            .step_by(READ_CHUNK)
            .map(|offset| {
                Ok(ReadContentResponse {
                    offset: size(offset),
                    data: wanted.slice(offset..length.min(offset + READ_CHUNK)),
                })
            })
            .collect();
        Ok(Response::new(Box::pin(iter(chunks))))
    }

    async fn status(
        &self,
        _request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        unserved()
    }

    /// Lists a namespace's uploads. An upload of shared bytes has no file
    /// in containerd's store, so containerd lists none. A listing with a
    /// filter is unimplemented.
    async fn list_statuses(
        &self,
        request: Request<ListStatusesRequest>,
    ) -> Result<Response<ListStatusesResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        if !request.into_inner().filters.is_empty() {
            return Err(Status::unimplemented(
                "the fake lists uploads with no filter",
            ));
        }
        let state = self.0.lock();
        let statuses = state
            .namespace(namespace)
            .into_iter()
            .flat_map(|namespace| &namespace.uploads)
            .filter(|(_, upload)| upload.shared.is_none())
            .map(|(reference, upload)| UploadStatus {
                started_at: Some(upload.started_at),
                updated_at: Some(upload.updated_at),
                r#ref: reference.clone(),
                offset: offset(upload),
                ..UploadStatus::default()
            })
            .collect();
        Ok(Response::new(ListStatusesResponse { statuses }))
    }

    type WriteStream = ReceiverStream<Result<WriteContentResponse, Status>>;

    /// Carries out a writer's messages as containerd's handler does.
    /// containerd reads the first message before it answers the call, so a
    /// refused first message fails the call itself. Every later refusal
    /// ends the stream. containerd answers a commit, and the end of the
    /// caller's side, with its last answer again.
    async fn write(
        &self,
        request: Request<Streaming<WriteContentRequest>>,
    ) -> Result<Response<Self::WriteStream>, Status> {
        let called = self.0.enter(&request);
        let mut requests = request.into_inner();
        let first = requests
            .message()
            .await?
            .ok_or_else(|| Status::unknown("EOF"))?;
        let (mut session, (answer, committed)) = {
            let mut state = self.0.lock();
            let mut session = open(&mut state, &called, &first)?;
            match step(&mut state, &called, &mut session, first) {
                Ok(stepped) => (session, stepped),
                Err(status) => {
                    release(&mut state, &called, &session);
                    return Err(status);
                }
            }
        };
        let (answers, stream) = mpsc::channel(4);
        let shared = self.0.clone();
        spawn(async move {
            let mut last = answer;
            let mut commits = committed;
            loop {
                if answers.send(Ok(last.clone())).await.is_err() {
                    break;
                }
                if commits {
                    let _ = answers.send(Ok(last.clone())).await;
                    break;
                }
                match requests.message().await {
                    Ok(Some(request)) => {
                        let stepped = step(&mut shared.lock(), &called, &mut session, request);
                        match stepped {
                            Ok((answer, committed)) => {
                                last = answer;
                                commits = committed;
                            }
                            Err(status) => {
                                let _ = answers.send(Err(status)).await;
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        let _ = answers.send(Ok(last.clone())).await;
                        break;
                    }
                    Err(_) => break,
                }
            }
            release(&mut shared.lock(), &called, &session);
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn abort(&self, request: Request<AbortRequest>) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let reference = request.into_inner().r#ref;
        let mut state = self.0.lock();
        let namespace = state
            .namespaces
            .get_mut(namespace)
            .filter(|namespace| namespace.uploads.contains_key(&reference))
            .ok_or_else(|| no_upload(&reference))?;
        if let Some(writer) = namespace
            .uploads
            .remove(&reference)
            .and_then(|upload| upload.writer)
        {
            namespace.orphaned.insert(reference.clone(), writer);
        }
        namespace.unlease(&called, INGEST_RESOURCE, &reference);
        Ok(Response::new(()))
    }
}

/// A blob's info as containerd gives it.
fn info(state: &State, digest: &str, held: &Held) -> Info {
    Info {
        digest: digest.to_owned(),
        size: state.blobs.get(digest).map_or(0, |blob| size(blob.len())),
        created_at: Some(held.created_at),
        updated_at: Some(held.updated_at),
        labels: held.labels.clone(),
    }
}

/// One writer's stream, as containerd's handler keeps it between messages.
struct Session {
    reference: String,
    /// The writer's number, where it holds the upload's lock.
    writer: Option<u64>,
    /// The size and the digest the messages have named so far. What a later
    /// message names replaces what an earlier one named.
    total: i64,
    expected: String,
    /// containerd keeps one answer and changes it field by field, so a
    /// field one message set stays in the answers after it.
    answer: WriteContentResponse,
}

/// Opens the upload a writer's first message names, putting it on the lease
/// before it takes the upload's lock, as containerd does
/// (`core/metadata/content.go`, `Writer`). A second writer of an upload
/// with bytes of its own is refused as locked. The fake answers as
/// unimplemented an open beside a writer still streaming to an upload
/// removed under it, an open of shared bytes beside another writer, and a
/// first message that names a total. Pamir's writer makes none of them.
fn open(
    state: &mut State,
    called: &Called,
    first: &WriteContentRequest,
) -> Result<Session, Status> {
    if first.r#ref.is_empty() {
        return Err(Status::invalid_argument(
            "first message must have a reference",
        ));
    }
    if first.total > 0 {
        return Err(Status::unimplemented(
            "the fake opens no upload whose first message names a total",
        ));
    }
    let namespace_name = called.namespace()?;
    let started_at = state.now();
    let number = state.next_writer();
    let shared = state
        .blobs
        .get(&first.expected)
        .map(|blob| size(blob.len()));
    let namespace = state.namespace_mut(namespace_name);
    if namespace.content.contains_key(&first.expected) {
        namespace.lease(called, CONTENT_RESOURCE, &first.expected)?;
        return Err(Status::already_exists(format!(
            "content {}: already exists",
            first.expected
        )));
    }
    namespace.leased(called)?;
    if namespace.orphaned.contains_key(&first.r#ref) {
        return Err(Status::unimplemented(
            "the fake opens no upload whose last writer still streams",
        ));
    }
    if let Some(upload) = namespace.uploads.get(&first.r#ref)
        && upload.writer.is_some()
    {
        if shared.is_some() {
            return Err(Status::unimplemented(
                "the fake opens no upload of shared bytes beside another writer",
            ));
        }
        return Err(locked(namespace_name, &first.r#ref, upload.started_at));
    }
    namespace.lease(called, INGEST_RESOURCE, &first.r#ref)?;
    namespace.exists = true;
    let upload = namespace
        .uploads
        .entry(first.r#ref.clone())
        .or_insert_with(|| Upload {
            started_at,
            updated_at: started_at,
            ..Upload::default()
        });
    upload.expires |= called.lease.is_none();
    upload.shared = shared.map(|size| (first.expected.clone(), size));
    let writer = upload.shared.is_none().then_some(number);
    if writer.is_some() {
        upload.writer = writer;
    }
    Ok(Session {
        reference: first.r#ref.clone(),
        writer,
        total: 0,
        expected: first.expected.clone(),
        answer: WriteContentResponse::default(),
    })
}

/// Lets go of the upload's lock when a writer's stream ends.
fn release(state: &mut State, called: &Called, session: &Session) {
    let Ok(namespace) = called.namespace() else {
        return;
    };
    let records = state.namespace_mut(namespace);
    if records.orphaned.get(&session.reference) == session.writer.as_ref() {
        records.orphaned.remove(&session.reference);
    }
    if let Some(upload) = records.uploads.get_mut(&session.reference)
        && upload.writer == session.writer
    {
        upload.writer = None;
    }
}

/// containerd's refusal of a second writer of an upload (containerd's
/// source, `plugins/content/local/locks.go`, `tryLock`). containerd's key
/// for an upload is its namespace, `1`, and its reference
/// (`core/metadata/snapshot.go`, `createKey`). The number counts within the
/// upload's own record, and each upload's record starts again.
fn locked(namespace: &str, reference: &str, started_at: Timestamp) -> Status {
    Status::unavailable(format!(
        "ref {namespace}/1/{reference} locked for 0s (since {}): unavailable",
        started_at.seconds
    ))
}

/// Carries out one message of an upload, as one turn of containerd's
/// handler does, and gives the answer and whether the message committed. A
/// message to an upload removed under its writer is refused as not found,
/// where containerd fails only at the commit; nothing sends one. A write or
/// a commit to shared bytes, and a write back at the first byte, are
/// unimplemented.
fn step(
    state: &mut State,
    called: &Called,
    session: &mut Session,
    request: WriteContentRequest,
) -> Result<(WriteContentResponse, bool), Status> {
    let namespace_name = called.namespace()?;
    let reference = session.reference.clone();
    let upload = state
        .namespace(namespace_name)
        .and_then(|namespace| namespace.uploads.get(&reference))
        .ok_or_else(|| no_upload(&reference))?;
    if session.writer.is_some() && upload.writer != session.writer {
        return Err(Status::unavailable("the writer no longer holds the upload"));
    }
    let reached = offset(upload);
    let shared = upload.shared.is_some();
    session.answer.action = request.action;
    session.answer.offset = reached;
    if !request.expected.is_empty() {
        session.expected.clone_from(&request.expected);
        let namespace = state.namespace_mut(namespace_name);
        if namespace.content.contains_key(&request.expected) {
            namespace.uploads.remove(&reference);
            namespace.unlease(called, INGEST_RESOURCE, &reference);
            return Err(Status::already_exists(format!(
                "blob with expected digest {} exists",
                request.expected
            )));
        }
    }
    if request.total > 0 {
        session.total = request.total;
    }
    let action = WriteAction::try_from(request.action)
        .map_err(|_| Status::unimplemented("the fake does not know this action"))?;
    match action {
        WriteAction::Stat => {
            let upload = state
                .namespace(namespace_name)
                .and_then(|namespace| namespace.uploads.get(&reference))
                .ok_or_else(|| no_upload(&reference))?;
            session.answer.digest = upload_digest(upload);
            session.answer.started_at = Some(upload.started_at);
            session.answer.updated_at = Some(upload.updated_at);
            session.answer.total = session.total;
            return Ok((session.answer.clone(), false));
        }
        WriteAction::Write | WriteAction::Commit => {}
    }
    if shared {
        return Err(Status::unimplemented(
            "the fake writes to no upload of shared bytes",
        ));
    }
    if request.offset == 0 && reached > 0 {
        return Err(Status::unimplemented(
            "the fake starts no upload again at its first byte",
        ));
    }
    if request.offset > 0 && request.offset != reached {
        return Err(Status::out_of_range(format!(
            "a write at byte {} of an upload at byte {reached}",
            request.offset
        )));
    }
    if !request.data.is_empty() {
        let now = state.now();
        if let Some(upload) = state
            .namespace_mut(namespace_name)
            .uploads
            .get_mut(&reference)
        {
            upload.data.extend_from_slice(&request.data);
            upload.digester.update(&request.data);
            upload.updated_at = now;
        }
        session.answer.offset += size(request.data.len());
    }
    session.answer.digest = match action {
        WriteAction::Commit => commit(state, called, session, request.labels)?,
        WriteAction::Stat | WriteAction::Write => state
            .namespace(namespace_name)
            .and_then(|namespace| namespace.uploads.get(&reference))
            .map(upload_digest)
            .unwrap_or_default(),
    };
    let committed = match action {
        WriteAction::Commit => true,
        WriteAction::Stat | WriteAction::Write => false,
    };
    Ok((session.answer.clone(), committed))
}

/// Commits an upload under its digest, hashed again with the digest's
/// algorithm (`plugins/content/local/writer.go`), and gives the digest. A
/// commit refused for its size or its digest leaves the upload as it was. A
/// commit under a lease that is gone, which loses the bytes in containerd
/// (`core/metadata/leases.go`, `addContentLease`), is unimplemented.
fn commit(
    state: &mut State,
    called: &Called,
    session: &Session,
    blob_labels: Labels,
) -> Result<String, Status> {
    labels("info", &blob_labels)?;
    let namespace_name = called.namespace()?;
    let reference = &session.reference;
    let (total, expected) = (session.total, session.expected.as_str());
    let upload = state
        .namespace(namespace_name)
        .and_then(|namespace| namespace.uploads.get(reference))
        .ok_or_else(|| no_upload(reference))?;
    let reached = size(upload.data.len());
    if total != 0 && total != reached {
        return Err(Status::failed_precondition(format!(
            "the upload has {reached} bytes, and the writer named {total}"
        )));
    }
    if expected.is_empty() {
        return Err(Status::unimplemented(
            "the fake commits no upload without a digest",
        ));
    }
    let algorithm = expected
        .parse::<Digest>()
        .map_or(Algorithm::Sha256, |expected| expected.algorithm());
    let actual = algorithm.digest(&upload.data).to_string();
    if expected != actual {
        return Err(Status::failed_precondition(format!(
            "unexpected commit digest {actual}, expected {expected}: failed precondition"
        )));
    }
    if state
        .namespace(namespace_name)
        .is_some_and(|namespace| namespace.leased(called).is_err())
    {
        return Err(Status::unimplemented(
            "the fake commits under no lease that is gone",
        ));
    }
    let bytes = Bytes::from(upload.data.clone());
    let now = state.now();
    state
        .namespace_mut(namespace_name)
        .lease(called, CONTENT_RESOURCE, &actual)?;
    state.blobs.entry(actual.clone()).or_insert(bytes);
    let namespace = state.namespace_mut(namespace_name);
    namespace.uploads.remove(reference);
    namespace.unlease(called, INGEST_RESOURCE, reference);
    namespace.content.insert(
        actual.clone(),
        Held {
            labels: stored(&blob_labels),
            created_at: now,
            updated_at: now,
        },
    );
    Ok(actual)
}
