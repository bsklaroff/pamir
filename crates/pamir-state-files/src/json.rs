//! How every file is written as JSON, and read back strictly.
//!
//! A reader refuses a file longer than a file of its kind may be, or one that
//! is not an object, before it parses anything. It then takes the version from
//! the object, so that a file of another version is told as that and not as
//! the first field the reader does not know. It reads the object into the
//! version's types. These refuse a field they do not know, one given twice,
//! and one that is missing. It builds the public value from them. Last, it
//! writes that value and compares the result with the file, as JSON values.
//! The comparison refuses whatever the types take that a writer never writes:
//! a set out of order, an object given as a list, a field given as `null`
//! that a writer leaves out, an address spelled another way. The order of an
//! object's fields, the spaces between them, and how a string's characters
//! are escaped are not compared.
//!
//! The file becomes a tree of JSON values only for the comparison, once the
//! types have taken it. A tree takes up to about 100 times the bytes of its
//! file, and the types refuse a hostile file before any tree exists.

use std::{fmt::Display, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    ReadError, RunNumber, WriteError,
    error::{malformed, refused},
};

/// Writes a file: one object, indented, with a newline at its end.
pub(crate) fn write<T: Serialize>(value: &T, maximum: usize) -> Result<Vec<u8>, WriteError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| WriteError::Encoding {
        reason: error.to_string(),
    })?;
    bytes.push(b'\n');
    if bytes.len() > maximum {
        return Err(WriteError::Length {
            length: bytes.len(),
            maximum,
        });
    }
    Ok(bytes)
}

/// The field every file has, read ahead of the rest. Reading it into a type
/// builds nothing of the fields it does not name, and refuses a second
/// `version`, of which a [`Value`] keeps the last.
#[derive(Deserialize)]
struct Head {
    version: u64,
}

/// Reads a file of `version` into its types, has `build` make the value from
/// them, and checks that what the value writes, by `written`, is the file.
pub(crate) fn read<F, V>(
    bytes: &[u8],
    version: u32,
    maximum: usize,
    build: impl FnOnce(F) -> Result<V, ReadError>,
    written: impl FnOnce(&V) -> F,
) -> Result<V, ReadError>
where
    F: DeserializeOwned + Serialize,
{
    if bytes.len() > maximum {
        return Err(malformed(format!(
            "the file is {} bytes, and a file of its kind is at most {maximum}",
            bytes.len()
        )));
    }
    // A derived type also takes a list of its fields in order, so only the
    // first byte tells an object.
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(malformed("the file is not an object"));
    }
    let head: Head = serde_json::from_slice(bytes).map_err(malformed)?;
    if head.version != u64::from(version) {
        return Err(ReadError::Version {
            found: head.version,
            read: version,
        });
    }
    let file: F = serde_json::from_slice(bytes).map_err(refused)?;
    let read = build(file)?;
    let document: Value = serde_json::from_slice(bytes).map_err(malformed)?;
    match serde_json::to_value(written(&read)) {
        Ok(value) if value == document => Ok(read),
        Ok(_) | Err(_) => Err(refused("a field is not written as this version writes it")),
    }
}

/// The field of a pod's file that names its run number, read alone. Reading
/// it into a type refuses a second `run_number`, of which a [`Value`] keeps
/// the last.
#[derive(Deserialize)]
struct RunNumberHead {
    run_number: String,
}

/// The run number a refused pod's file names, where it reads as one. A file is
/// refused only once [`read`] has found it an object of a size it may have.
pub(crate) fn run_number(bytes: &[u8]) -> Option<RunNumber> {
    let head: RunNumberHead = serde_json::from_slice(bytes).ok()?;
    head.run_number.parse().ok()
}

/// Reads a field's text as the type it holds.
pub(crate) fn parse<T>(field: &str, text: &str) -> Result<T, ReadError>
where
    T: FromStr,
    T::Err: Display,
{
    text.parse()
        .map_err(|error| refused(format!("`{field}` {text:?}: {error}")))
}

/// Reads an `Option` field that has to be there, as `null` where it holds
/// nothing. serde takes a missing `Option` field as `None` unless told
/// otherwise.
pub(crate) fn required<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
