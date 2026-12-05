//! Integration tests of `pamir-state-files`, through the interface pamird, the
//! relay, and the registry use.

mod labels;
mod names;
mod paths;
mod pod;
mod registry;
mod relay;
mod status;

use std::{error::Error, fmt::Write};

use pamir_state_files::{Label, Labels, ReadError, ShapeError};
use serde_json::Value;

/// Labels from pairs of a key and a value.
fn labels(pairs: &[(&str, &str)]) -> Result<Labels, ShapeError> {
    Labels::new(
        pairs
            .iter()
            .map(|(key, value)| Label {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            })
            .collect(),
    )
}

/// The file with the field at `pointer` changed to `value`.
fn changed(bytes: &[u8], pointer: &str, value: Value) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut document: Value = serde_json::from_slice(bytes)?;
    *document.pointer_mut(pointer).ok_or("no such field")? = value;
    Ok(serde_json::to_vec_pretty(&document)?)
}

/// A reader's outcome for a file, in a word.
fn outcome<T>(result: &Result<T, ReadError>) -> &'static str {
    match result {
        Ok(_) => "read",
        Err(ReadError::Version { .. }) => "another version",
        Err(ReadError::Refused { .. }) => "refused",
        Err(ReadError::Malformed { .. }) => "malformed",
    }
}

/// Each outcome of reading the file with a field it does not know added to
/// each object in turn, and with each field removed in turn. A reader must
/// refuse every one, so that a newer writer's addition or a file cut by hand
/// is never read as something it does not say.
fn each_field_added_and_removed<T>(
    bytes: &[u8],
    read: impl Fn(&[u8]) -> Result<T, ReadError>,
) -> Result<String, Box<dyn Error>> {
    let document: Value = serde_json::from_slice(bytes)?;
    let mut pointers = Vec::new();
    objects(&document, "", &mut pointers);
    let mut outcomes = String::new();
    for pointer in &pointers {
        let mut added = document.clone();
        if let Some(Value::Object(fields)) = added.pointer_mut(pointer) {
            fields.insert("surprise".to_owned(), Value::Bool(true));
        }
        let result = read(&serde_json::to_vec(&added)?);
        writeln!(outcomes, "{pointer}/surprise added: {}", outcome(&result))?;
        let Some(Value::Object(fields)) = document.pointer(pointer) else {
            continue;
        };
        for key in fields.keys() {
            let mut removed = document.clone();
            if let Some(Value::Object(fields)) = removed.pointer_mut(pointer) {
                fields.remove(key);
            }
            let result = read(&serde_json::to_vec(&removed)?);
            writeln!(outcomes, "{pointer}/{key} removed: {}", outcome(&result))?;
        }
    }
    Ok(outcomes)
}

/// Gathers the pointer of every object in a document.
fn objects(value: &Value, pointer: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            found.push(pointer.to_owned());
            for (key, field) in fields {
                objects(field, &format!("{pointer}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                objects(item, &format!("{pointer}/{index}"), found);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Checks that a reader refuses the file cut short at any byte before its
/// object ends.
fn cut_at_every_length<T>(
    bytes: &[u8],
    read: impl Fn(&[u8]) -> Result<T, ReadError>,
) -> Result<(), String> {
    let whole = bytes.trim_ascii_end();
    for length in 0..whole.len() {
        if read(&whole[..length]).is_ok() {
            return Err(format!("the file cut to {length} bytes was read"));
        }
    }
    Ok(())
}
