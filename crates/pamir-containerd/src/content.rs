//! Reading a blob whole to a bound, and writing one.
//!
//! A blob is read one of two ways. A manifest, an index, or a config is read
//! whole, into memory, up to a size its caller gives. A layer is read as a
//! stream, a message at a time, by the generated `read` call as it is, made
//! through [`Namespaced::without_deadline`].

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
    time::Duration,
};

use pamir_image_store::record::Digest;
use prost::bytes::Bytes;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status, Streaming};

use crate::{
    api::containerd::services::content::v1::{
        AbortRequest, InfoRequest, ReadContentRequest, WriteAction, WriteContentRequest,
        WriteContentResponse,
    },
    client::Namespaced,
    failure::{Failure, failure},
};

/// The most bytes one message of an upload carries. containerd takes a
/// message of up to 16 MiB, and sends a blob back 1 MiB at a time.
const WRITE_CHUNK: usize = 1 << 20;

/// A failure to read a blob whole.
#[derive(Debug)]
pub enum ReadError {
    /// The blob is longer than its reader allows.
    TooLong {
        /// The blob's size.
        size: u64,
        /// The most bytes the reader allows.
        limit: u64,
    },
    /// The read ended before the size containerd gave for the blob.
    Short {
        /// The blob's size.
        size: u64,
        /// The bytes read.
        read: u64,
    },
    /// The call failed.
    Call(Status),
}

impl Display for ReadError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { size, limit } => write!(
                formatter,
                "the blob has {size} bytes, and at most {limit} are read whole"
            ),
            Self::Short { size, read } => write!(
                formatter,
                "the blob has {size} bytes, and the read ended after {read}"
            ),
            Self::Call(status) => write!(formatter, "{status}"),
        }
    }
}

impl Error for ReadError {}

impl From<Status> for ReadError {
    fn from(status: Status) -> ReadError {
        ReadError::Call(status)
    }
}

/// Reads a blob whole, if it has at most `limit` bytes. containerd is asked
/// the blob's size first, and a longer blob is refused with none of it read.
/// A read that ends short of that size is refused too.
/// The question and the read are two calls, each held to the calls'
/// deadline, so the whole read takes at most twice that.
pub async fn read_whole(
    calls: &Namespaced,
    digest: &Digest,
    limit: u64,
) -> Result<Vec<u8>, ReadError> {
    let mut content = calls.content();
    let info = content
        .info(InfoRequest {
            digest: digest.to_string(),
        })
        .await?
        .into_inner()
        .info
        .unwrap_or_default();
    let size = u64::try_from(info.size).unwrap_or(0);
    if size > limit {
        return Err(ReadError::TooLong { size, limit });
    }
    let mut messages = content
        .read(ReadContentRequest {
            digest: digest.to_string(),
            offset: 0,
            size: info.size,
        })
        .await?
        .into_inner();
    let mut blob = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    while let Some(message) = messages.message().await? {
        blob.extend_from_slice(&message.data);
        // The store answered a size, and a blob does not grow. The bound is
        // held all the same against a store that sends more.
        let read = u64::try_from(blob.len()).unwrap_or(u64::MAX);
        if read > limit {
            return Err(ReadError::TooLong { size: read, limit });
        }
    }
    let read = u64::try_from(blob.len()).unwrap_or(u64::MAX);
    if read < size {
        return Err(ReadError::Short { size, read });
    }
    Ok(blob)
}

/// containerd's answer to a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Committed {
    /// The bytes were stored under the digest.
    Written,
    /// The namespace holds a blob of that digest already, and containerd
    /// stored nothing. The answer says no more than that. containerd most
    /// often found the blob before it compared this upload's bytes with the
    /// digest, and put nothing on the calls' lease. A blob committed by
    /// another call at the same moment is found after the comparison, and
    /// put on the lease. A caller that wants the blob held adds it to the
    /// lease itself, either way. containerd writes none of the commit's
    /// labels on the blob there, so a caller that needs them updates the
    /// blob.
    AlreadyThere,
}

/// An upload of one blob.
///
/// The writer opens an upload with a reference and no digest. containerd
/// then makes an upload of its own for the bytes, and has no blob to answer
/// with in their place. A digest is named only at the commit.
///
/// The upload's stream has no deadline, since it lasts as long as the blob.
/// containerd answers each message once it has written the message's bytes,
/// so each answer is waited for no longer than the client's deadline.
pub struct Writer {
    calls: Namespaced,
    reference: String,
    requests: mpsc::Sender<WriteContentRequest>,
    responses: Streaming<WriteContentResponse>,
    offset: i64,
}

impl Writer {
    /// Opens the upload a reference names, or takes one up again at the
    /// byte it reached. An upload opened through leased calls is under
    /// their lease.
    pub async fn open(calls: &Namespaced, reference: &str) -> Result<Writer, Status> {
        let (requests, stream) = mpsc::channel(1);
        let first = WriteContentRequest {
            action: WriteAction::Stat.into(),
            r#ref: reference.to_owned(),
            ..WriteContentRequest::default()
        };
        // containerd answers the call with its answer to the first message,
        // so that message is queued before the call is made.
        requests.send(first).await.map_err(|_| closed())?;
        let mut content = calls.without_deadline().content();
        let responses = within(calls.deadline(), async {
            Ok(content
                .write(ReceiverStream::new(stream))
                .await?
                .into_inner())
        })
        .await?;
        let mut writer = Writer {
            calls: calls.clone(),
            reference: reference.to_owned(),
            requests,
            responses,
            offset: 0,
        };
        writer.offset = writer.answer().await?.offset;
        Ok(writer)
    }

    /// The bytes containerd holds of this upload.
    pub fn offset(&self) -> u64 {
        u64::try_from(self.offset).unwrap_or(0)
    }

    /// Writes bytes at the upload's end, at most 1 MiB to a message, and
    /// returns when containerd has answered for them all. The wait holds a
    /// fast sender to the pace containerd takes the bytes in at.
    pub async fn write(&mut self, mut data: Bytes) -> Result<(), Status> {
        while !data.is_empty() {
            let chunk = data.split_to(data.len().min(WRITE_CHUNK));
            let request = WriteContentRequest {
                action: WriteAction::Write.into(),
                r#ref: self.reference.clone(),
                offset: self.offset,
                data: chunk,
                ..WriteContentRequest::default()
            };
            self.requests.send(request).await.map_err(|_| closed())?;
            self.offset = self.answer().await?.offset;
        }
        Ok(())
    }

    /// Commits the upload under a digest its caller computed, with the
    /// labels containerd's collector follows.
    ///
    /// A commit that containerd refuses gives the upload up. containerd's
    /// collector would remove the upload only once no lease holds it, and
    /// the abort frees its bytes now and takes it off the lease. A commit
    /// that fails as unknown leaves the upload where it was, to be opened
    /// again.
    ///
    /// containerd syncs the blob to disk as it commits, and reads it whole
    /// again to hash it where the digest is not SHA-256. The answer has the
    /// client's deadline all the same, so a very large blob on a slow disk
    /// can fail as unknown.
    pub async fn commit(
        mut self,
        digest: &Digest,
        labels: BTreeMap<String, String>,
    ) -> Result<Committed, Status> {
        let request = WriteContentRequest {
            action: WriteAction::Commit.into(),
            r#ref: self.reference.clone(),
            total: self.offset,
            expected: digest.to_string(),
            offset: self.offset,
            labels: labels.into_iter().collect(),
            ..WriteContentRequest::default()
        };
        self.requests.send(request).await.map_err(|_| closed())?;
        let Err(refusal) = self.answer().await else {
            return Ok(Committed::Written);
        };
        if refusal.code() == Code::AlreadyExists {
            // containerd drops the upload itself when it holds the blob.
            return Ok(Committed::AlreadyThere);
        }
        match failure(&refusal) {
            Failure::Refused => {
                // containerd may already have dropped the upload, and then
                // has none to abort. The commit's own answer is the one its
                // caller needs.
                let _ = self.abort().await;
            }
            Failure::NotThere | Failure::Unknown => {}
        }
        Err(refusal)
    }

    /// Gives the upload up, and has containerd drop the bytes it holds.
    ///
    /// containerd holds an upload's files while its writer's stream is
    /// open, and an abort sent meanwhile races containerd's own writer. The
    /// writer therefore ends its side of the stream, and waits for
    /// containerd to end the other, before it asks for the abort.
    pub async fn abort(self) -> Result<(), Status> {
        let Writer {
            calls,
            reference,
            requests,
            mut responses,
            offset: _,
        } = self;
        drop(requests);
        // The stream ends with containerd's last answer or with an error.
        // Either way containerd has let the upload go. A containerd that
        // hangs is waited for no longer than a call's deadline.
        let drained = async { while let Ok(Some(_)) = responses.message().await {} };
        let _ = timeout(calls.deadline(), drained).await;
        calls
            .content()
            .abort(AbortRequest { r#ref: reference })
            .await?;
        Ok(())
    }

    async fn answer(&mut self) -> Result<WriteContentResponse, Status> {
        let deadline = self.calls.deadline();
        within(deadline, async {
            self.responses.message().await?.ok_or_else(closed)
        })
        .await
    }
}

/// Waits for one of containerd's answers to an upload's messages, for no
/// longer than `deadline`.
async fn within<T>(
    deadline: Duration,
    answer: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    timeout(deadline, answer).await.unwrap_or_else(|_| {
        Err(Status::deadline_exceeded(
            "containerd did not answer the upload's message before the deadline",
        ))
    })
}

/// The status of an upload whose stream ended with no answer. containerd may
/// have acted on the last message.
fn closed() -> Status {
    Status::unavailable("containerd ended the upload's stream")
}
