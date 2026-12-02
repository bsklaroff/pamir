//! The fake's services, each implemented from the trait containerd's schema
//! generates.

mod containers;
mod content;
mod diff;
mod events;
mod images;
mod introspection;
mod leases;
mod namespaces;
mod snapshots;
pub(crate) mod tasks;
mod transfer;
mod version;

use std::sync::Arc;

use crate::state::Shared;

/// The implementation of every service the fake serves.
#[derive(Clone)]
pub(crate) struct Service(pub(crate) Arc<Shared>);

/// Returns `true` if a digest reads as containerd's `go-digest` reads one:
/// an algorithm it knows and its hexadecimal of the right length. go-digest
/// takes SHA-384 as well as SHA-256 and SHA-512, so a call that names a
/// SHA-384 digest finds no blob rather than being refused.
fn valid_digest(text: &str) -> bool {
    let Some((algorithm, encoded)) = text.split_once(':') else {
        return false;
    };
    let length = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ => return false,
    };
    encoded.len() == length
        && encoded
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'f' | b'0'..=b'9'))
}
