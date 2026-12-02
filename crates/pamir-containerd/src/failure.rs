//! The three kinds of failed call.
//!
//! The client retries no call. A caller decides what to do with a failure,
//! and the choice depends on whether containerd acted on the call.

use std::{error::Error, iter::successors};

use tonic::{Code, Status};

use crate::client::NotThere;

/// The failure that ended a call. Each one tells the caller whether
/// containerd acted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// containerd refused the call, and its outcome is known: not found,
    /// already there, a precondition, an argument it does not take. A
    /// refused call may still have changed something, as a refused pull
    /// keeps the blobs it fetched on its lease.
    Refused,
    /// The connection was never made, so containerd did nothing.
    NotThere,
    /// There was no clear answer, and containerd may or may not have carried
    /// the call out. A caller makes the call again with the same name. If
    /// containerd answers the retry with `AlreadyExists`, the first call
    /// succeeded.
    ///
    /// containerd also answers `Unknown` or `Internal` for an error it does
    /// not classify, such as a bad spec or a mount that failed, and such an
    /// error comes back each time the call is made. A caller therefore
    /// retries with a growing wait and a cap, and reports the failure once
    /// the cap is reached.
    Unknown,
}

/// The start of the message of tonic's status for an answer longer than the
/// client takes.
const TOO_LONG: &str = "Error, decoded message length too large";

/// Says which failure a status is. A status that carries the connection's
/// own error is [`Failure::NotThere`] where the socket could not be opened,
/// and [`Failure::Unknown`] otherwise. Any other is told by its code, except
/// tonic's `OutOfRange` for an answer longer than the client takes
/// (`src/codec/decode.rs`), which is unknown and known by its message. The
/// match below says which codes are unknown and which are refusals.
pub fn failure(status: &Status) -> Failure {
    if let Some(cause) = Error::source(status) {
        let not_there =
            successors(Some(cause), |&error| error.source()).any(|error| error.is::<NotThere>());
        return if not_there {
            Failure::NotThere
        } else {
            Failure::Unknown
        };
    }
    if status.code() == Code::OutOfRange && status.message().starts_with(TOO_LONG) {
        return Failure::Unknown;
    }
    // tonic makes no failure with the code `Ok`, and the arm only makes the
    // match whole.
    match status.code() {
        Code::Ok
        | Code::Cancelled
        | Code::DeadlineExceeded
        | Code::Unavailable
        | Code::Internal
        | Code::Unknown
        | Code::Aborted
        | Code::DataLoss => Failure::Unknown,
        Code::InvalidArgument
        | Code::NotFound
        | Code::AlreadyExists
        | Code::PermissionDenied
        | Code::ResourceExhausted
        | Code::FailedPrecondition
        | Code::OutOfRange
        | Code::Unimplemented
        | Code::Unauthenticated => Failure::Refused,
    }
}
