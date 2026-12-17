//! The state files the services leave for each other, worked out from the
//! records: the relay's files, from the worker role's records, and the
//! registry's namespace files, from the control role's records. Beside them,
//! the values the netwall's tables take from the worker's config. Each is a
//! plain function, so the same records give the same bytes. The control role's
//! decisions ask the same functions, so a config is stored only where every
//! file of it can be worked out. `crate::limits` holds every record to limits
//! under which each file fits its length.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_state_files::ShapeError;

pub mod netwall;
pub mod registry;
pub mod relay;

/// A record a state file cannot be worked out from.
#[derive(Debug)]
pub enum FileError {
    /// A value of the records is not one the file takes, such as a name that
    /// is not a DNS label.
    Value { field: &'static str, reason: String },
    /// The file's checks refused what the records hold.
    Shape(ShapeError),
}

impl Display for FileError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            FileError::Value { field, reason } => write!(formatter, "`{field}`: {reason}"),
            FileError::Shape(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for FileError {}

impl From<ShapeError> for FileError {
    fn from(error: ShapeError) -> FileError {
        FileError::Shape(error)
    }
}

/// Parses `text` as the value of `field`.
pub(crate) fn parse<T: FromStr>(field: &'static str, text: &str) -> Result<T, FileError>
where
    T::Err: Display,
{
    text.parse().map_err(|error: T::Err| FileError::Value {
        field,
        reason: format!("`{text}`: {error}"),
    })
}

/// A value the control role fills in before it sends a config, which a
/// worker's config therefore holds.
pub(crate) fn filled<T>(field: &'static str, value: Option<T>) -> Result<T, FileError> {
    value.ok_or_else(|| FileError::Value {
        field,
        reason: "it is not filled in, as the control role sends it".to_owned(),
    })
}
