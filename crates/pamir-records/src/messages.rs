//! The messages to the relay and the registry, worked out from the records:
//! the values of the relay API, from the worker role's records, and those of
//! the registry API, from the control role's. Each is a plain function, so the
//! same records give the same value, and everything can be said again from
//! them. The control role's decisions ask the same functions, so a config or a
//! pod is stored only where every message of it can be made. `crate::limits`
//! holds every record to limits under which each message fits its length.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

pub mod registry;
pub mod relay;

/// A record that a value cannot be worked out from.
#[derive(Debug)]
pub enum MessageError {
    /// A value of the records is not one that is taken, such as a name that is
    /// not a DNS label.
    Value { field: &'static str, reason: String },
    /// The checks of the relay API's value refused what the records hold.
    Relay(pamir_relay_api::ShapeError),
    /// The checks of the registry API's value refused what the records hold.
    Registry(pamir_registry_api::ShapeError),
}

impl Display for MessageError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            MessageError::Value { field, reason } => write!(formatter, "`{field}`: {reason}"),
            MessageError::Relay(error) => Display::fmt(error, formatter),
            MessageError::Registry(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for MessageError {}

impl From<pamir_relay_api::ShapeError> for MessageError {
    fn from(error: pamir_relay_api::ShapeError) -> MessageError {
        MessageError::Relay(error)
    }
}

impl From<pamir_registry_api::ShapeError> for MessageError {
    fn from(error: pamir_registry_api::ShapeError) -> MessageError {
        MessageError::Registry(error)
    }
}

/// Parses `text` as the value of `field`.
pub(crate) fn parse<T: FromStr>(field: &'static str, text: &str) -> Result<T, MessageError>
where
    T::Err: Display,
{
    text.parse().map_err(|error: T::Err| MessageError::Value {
        field,
        reason: format!("`{text}`: {error}"),
    })
}

/// A value the control role fills in before it sends a config, which a
/// worker's config therefore holds.
pub(crate) fn filled<T>(field: &'static str, value: Option<T>) -> Result<T, MessageError> {
    value.ok_or_else(|| MessageError::Value {
        field,
        reason: "it is not filled in, as the control role sends it".to_owned(),
    })
}
