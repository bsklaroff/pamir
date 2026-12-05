//! The one transfer Pamir asks of containerd: a pull from a registry into
//! the image store, unpacked as it lands.
//!
//! A transfer's two ends travel as messages of any type. containerd finds
//! the type by its full name alone, with nothing in front of it, where the
//! usual form of such a name has a host and a slash.

use prost::Message;
use prost_types::Any;

use crate::api::containerd::{
    services::transfer::v1::TransferRequest,
    types::{
        Platform,
        transfer::{ImageStore, OciRegistry, UnpackConfiguration},
    },
};

fn any(type_name: &str, message: &impl Message) -> Any {
    Any {
        type_url: type_name.to_owned(),
        value: message.encode_to_vec(),
    }
}

/// The request that pulls the image at `reference`, records it under `name`,
/// and unpacks it for a snapshotter. The call returns when the image is
/// there. It carries no credentials and reports no progress.
///
/// The request names no resolver, so containerd reads none of the node's
/// registry configuration in `/etc/containerd/certs.d`: no mirror, no
/// authority, and no `skip_verify` (containerd's source,
/// `core/transfer/registry/registry.go`). containerd trusts the system's
/// authorities alone.
pub fn pull(reference: &str, name: &str, snapshotter: &str) -> TransferRequest {
    // Pamir runs on x86-64 Linux alone.
    let platform = Platform {
        os: "linux".to_owned(),
        architecture: "amd64".to_owned(),
        ..Platform::default()
    };
    let source = OciRegistry {
        reference: reference.to_owned(),
        resolver: None,
    };
    let destination = ImageStore {
        name: name.to_owned(),
        platforms: vec![platform.clone()],
        unpacks: vec![UnpackConfiguration {
            platform: Some(platform),
            snapshotter: snapshotter.to_owned(),
        }],
        ..ImageStore::default()
    };
    TransferRequest {
        source: Some(any("containerd.types.transfer.OCIRegistry", &source)),
        destination: Some(any("containerd.types.transfer.ImageStore", &destination)),
        options: None,
    }
}
