//! The one error of the values of this crate.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    num::NonZeroU16,
    str::FromStr,
};

use pamir_identifiers::RunNumber;

use crate::Reason;

/// A value whose parts neither end may be told, or a message that holds no
/// such value.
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
    /// `system` has no management API, so nothing names a caller of one.
    SystemApi,
    /// A reason is empty, longer than [`Reason::MAXIMUM_LENGTH`], or holds a
    /// character that is not printable ASCII.
    Reason,
    /// The relay's answer to a machine names a port that the machine does not
    /// publish.
    Unpublished,
    /// A field that a message always holds is unset.
    Missing { field: &'static str },
    /// The text or the number of a field that pamird sent is no value of its
    /// type, such as a name that is no DNS label.
    Value {
        field: &'static str,
        text: String,
        reason: String,
    },
    /// A field that the relay sent is no value of its type. pamird logs this,
    /// and trusts nothing the relay sends, so it holds nothing of the text.
    Unread { field: &'static str },
}

impl Display for ShapeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repeated { set, entry } => write!(formatter, "`{set}` holds `{entry}` twice"),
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
                "a reason has 1 to {} bytes, each printable ASCII",
                Reason::MAXIMUM_LENGTH
            ),
            Self::Unpublished => {
                formatter.write_str("`unbound` names a port that the machine does not publish")
            }
            Self::Missing { field } => write!(formatter, "`{field}` is not given"),
            Self::Value {
                field,
                text,
                reason,
            } => write!(formatter, "`{field}` {text:?}: {reason}"),
            Self::Unread { field } => write!(formatter, "`{field}` does not read"),
        }
    }
}

impl Error for ShapeError {}

/// Reads the text of a field that pamird sent as the type it holds.
pub(crate) fn parse<T>(field: &'static str, text: &str) -> Result<T, ShapeError>
where
    T: FromStr,
    T::Err: Display,
{
    text.parse().map_err(|error: T::Err| ShapeError::Value {
        field,
        text: text.to_owned(),
        reason: error.to_string(),
    })
}

/// A field that a message always holds.
pub(crate) fn given<T>(field: &'static str, value: Option<T>) -> Result<T, ShapeError> {
    value.ok_or(ShapeError::Missing { field })
}

/// A TCP port, from the number a message holds.
pub(crate) fn port(number: u32) -> Option<NonZeroU16> {
    u16::try_from(number).ok().and_then(NonZeroU16::new)
}

/// A run's number, which is never 0: pamird numbers runs from 1, so a 0 is a
/// field that was not given.
pub(crate) fn run_number(number: u64) -> Result<RunNumber, ShapeError> {
    match number {
        0 => Err(ShapeError::Missing {
            field: "run_number",
        }),
        number => Ok(RunNumber::new(number)),
    }
}
