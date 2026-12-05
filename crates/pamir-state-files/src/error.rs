//! The errors of a reader, a writer, and a value's constructor, and the text
//! they carry.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{RunNumber, registry};

/// The most bytes a status's reason has. A refusal's text is held to it too.
pub(crate) const REASON_LENGTH: usize = 1024;

/// The text [`ReadError`] prints ahead of a refusal's reason.
const REFUSED: &str = "the file is refused: ";

/// The text [`ReadError`] prints ahead of the reason a file cannot be read.
const MALFORMED: &str = "the file cannot be read: ";

/// The ending [`fit`] gives a text it cut short.
const CUT: &str = "...";

/// Returns `true` for a character a reason may not hold: any that is not
/// printable ASCII. pamird is root, and passes a reason the relay writes on to
/// its log and its callers. Outside printable ASCII are the characters that
/// would let the relay start a line of its own, drive a terminal, turn text
/// right to left, or hide text as characters that show as nothing.
pub(crate) fn unfit(character: char) -> bool {
    !(' '..='~').contains(&character)
}

/// Makes text printable ASCII of at most `maximum` bytes: each unfit
/// character escaped, as `\u{e9}`, and a text past `maximum` cut between two
/// characters or escapes and ended with `...`. A refusal's text quotes the
/// file it refuses. The relay writes a status's file, and no one trusts the
/// relay.
pub(crate) fn fit(text: &str, maximum: usize) -> String {
    let room = maximum - CUT.len();
    let mut fitted = String::new();
    let mut cut = 0;
    for character in text.chars() {
        if unfit(character) {
            fitted.extend(character.escape_unicode());
        } else {
            fitted.push(character);
        }
        if fitted.len() <= room {
            cut = fitted.len();
        }
        if fitted.len() > maximum {
            fitted.truncate(cut);
            fitted.push_str(CUT);
            break;
        }
    }
    fitted
}

/// A refusal of a file, its text fitted so that the whole sentence
/// [`ReadError`] prints makes a status's reason.
pub(crate) fn refused(reason: impl Display) -> ReadError {
    ReadError::Refused {
        run_number: None,
        reason: fit(&reason.to_string(), REASON_LENGTH - REFUSED.len()),
    }
}

/// A file that cannot be read, its text fitted as a refusal's text is.
pub(crate) fn malformed(reason: impl Display) -> ReadError {
    ReadError::Malformed {
        reason: fit(&reason.to_string(), REASON_LENGTH - MALFORMED.len()),
    }
}

/// A file that could not be read. The three kinds are answered differently.
///
/// Each error this crate returns prints as a sentence of printable ASCII of at
/// most 1,024 bytes, and [`crate::status::Reason::new`] takes it. An error a
/// caller builds holds whatever text the caller gave it, and
/// [`crate::status::Reason::lossy`] makes a reason of that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The file is of another version of its format. Nothing is wrong with
    /// it: the service that wrote it is of another release, and the reader
    /// waits for the file to be written again.
    Version { found: u64, read: u32 },
    /// The file has this reader's version, and something in it is refused,
    /// which is a fault in its writer. A pod's file gives its run number where
    /// that field could be read, so that the relay answers that run as
    /// failed.
    Refused {
        run_number: Option<RunNumber>,
        reason: String,
    },
    /// The bytes are not one JSON object with a version, or are more than a
    /// file of their kind may be.
    Malformed { reason: String },
}

impl ReadError {
    /// Gives a refusal of a pod's file the run number the file names, worked
    /// out only for a refusal.
    pub(crate) fn with_run_number(self, run_number: impl FnOnce() -> Option<RunNumber>) -> Self {
        match self {
            Self::Refused { reason, .. } => Self::Refused {
                run_number: run_number(),
                reason,
            },
            Self::Version { .. } | Self::Malformed { .. } => self,
        }
    }
}

impl Display for ReadError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version { found, read } => write!(
                formatter,
                "the file is of version {found} of its format, and this program reads version \
                 {read}"
            ),
            Self::Refused { reason, .. } => write!(formatter, "{REFUSED}{reason}"),
            Self::Malformed { reason } => write!(formatter, "{MALFORMED}{reason}"),
        }
    }
}

impl Error for ReadError {}

/// A value that could not be written as a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The file would be longer than a file of its kind may be.
    Length { length: usize, maximum: usize },
    /// The JSON writer refused the value. No value of this crate's types gives
    /// the writer a reason to refuse it.
    Encoding { reason: String },
}

impl Display for WriteError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length { length, maximum } => write!(
                formatter,
                "the file would be {length} bytes, and a file of its kind is at most {maximum}"
            ),
            Self::Encoding { reason } => write!(formatter, "the file cannot be written: {reason}"),
        }
    }
}

impl Error for WriteError {}

/// A value whose parts no file of its kind may hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShapeError {
    /// Two entries of a set are one.
    Repeated { set: &'static str, entry: String },
    /// An entry of a caller list by label has no label. It would admit every
    /// pod of its kind.
    NoLabels,
    /// A pod with no netshim has an egress proxy, a listener, or an upstream.
    /// The relay carries each of these through the pod's socket directory, and
    /// such a pod has none.
    NoNetshim,
    /// A pod's egress proxy or upstream leads to one of the pod's own
    /// listeners.
    Itself,
    /// `system` has no management API, so its file names no caller of one.
    SystemApi,
    /// A reason is empty, longer than
    /// [`crate::status::Reason::MAXIMUM_LENGTH`], or holds a character that is
    /// not printable ASCII.
    Reason,
    /// A key's id is empty or holds a control character, or the key is empty
    /// or holds a NUL.
    Key,
    /// A path is not absolute, holds `..` or a NUL, is too long, or is not
    /// UTF-8.
    Path { field: &'static str },
}

impl Display for ShapeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repeated { set, entry } => {
                write!(formatter, "`{set}` holds `{entry}` twice")
            }
            Self::NoLabels => formatter.write_str("a caller by label names no label"),
            Self::NoNetshim => formatter
                .write_str("a pod with no netshim has an egress proxy, a listener, or an upstream"),
            Self::Itself => {
                formatter.write_str("a pod's egress proxy or upstream leads to the pod itself")
            }
            Self::SystemApi => {
                formatter.write_str("`system` has no management API, so no caller of one")
            }
            Self::Reason => write!(
                formatter,
                "a reason has 1 to {REASON_LENGTH} bytes, each printable ASCII"
            ),
            Self::Key => formatter.write_str(
                "a key's id is text with no control character, and its key is text with no NUL",
            ),
            Self::Path { field } => write!(
                formatter,
                "`{field}` is not an absolute UTF-8 path of at most {} bytes with no `..` and \
                 no NUL",
                registry::Machine::MAXIMUM_PATH_LENGTH
            ),
        }
    }
}

impl Error for ShapeError {}
