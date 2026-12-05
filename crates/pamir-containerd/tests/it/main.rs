//! Integration tests of `pamir-containerd`, against the fake containerd that
//! serves containerd's protocol inside the test's process, or against a real
//! containerd. See [`rig`].

mod connection;
mod content;
mod failure;
mod follow;
mod pod;
mod proxy;
mod registry;
mod rig;
mod store;
mod unpack;

use std::{error::Error, time::Duration};

use pamir_containerd::{
    api::containerd::services::{
        leases::v1::{CreateRequest, ListResourcesRequest},
        snapshots::v1::StatSnapshotRequest,
    },
    client::Namespaced,
    follow::Followed,
};
use pamir_image_store::{
    lease::{Expiry, Lease, LeaseId},
    namespace::ContainerdNamespace,
    record::Algorithm,
};
use pamir_wire_format::name::Namespace;
use prost::bytes::Bytes;
use tokio::{sync::mpsc::Receiver, time::sleep};
use tonic::{Code, Status};

use crate::rig::Rig;

/// The outcome of a test.
type Outcome = Result<(), Box<dyn Error>>;

/// The snapshotter that unpacks the tests' images.
const SNAPSHOTTER: &str = "overlayfs";

/// The containerd namespace of a Pamir namespace.
fn namespace(name: &str) -> Result<ContainerdNamespace, Box<dyn Error>> {
    Ok(ContainerdNamespace::from(&name.parse::<Namespace>()?))
}

/// Makes the lease over the blobs pushed to a repository, as the registry
/// does. containerd's collector may run at any moment, and keeps a blob only
/// while something holds it. The lease ends at the start of 2100.
async fn uploading(calls: &Namespaced, repository: &str) -> Result<LeaseId, Box<dyn Error>> {
    let lease: LeaseId = format!("pamir-test-upload-{repository}").parse()?;
    let labels = Lease::Upload {
        repository: repository.parse()?,
        expires: Expiry::from_unix(4_102_444_800),
    }
    .labels();
    calls
        .leases()
        .create(CreateRequest {
            id: lease.to_string(),
            labels: labels.into_iter().collect(),
        })
        .await?;
    Ok(lease)
}

/// An image's config for linux/amd64, naming one layer's diff id.
fn image_config(diff_id: &str) -> Bytes {
    Bytes::from(format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":["{diff_id}"]}}}}"#
    ))
}

/// An image's manifest naming its config and one gzipped layer, by their
/// digests under `algorithm`.
fn image_manifest(config: &[u8], layer: &[u8], algorithm: Algorithm) -> Bytes {
    Bytes::from(format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{}}}]}}"#,
        algorithm.digest(config),
        config.len(),
        algorithm.digest(layer),
        layer.len(),
    ))
}

/// The resources a lease holds, each as its type and its id.
async fn held(calls: &Namespaced, lease: &LeaseId) -> Result<Vec<(String, String)>, Status> {
    let resources = calls
        .leases()
        .list_resources(ListResourcesRequest {
            id: lease.to_string(),
        })
        .await?
        .into_inner()
        .resources;
    Ok(resources
        .into_iter()
        .map(|resource| (resource.r#type, resource.id))
        .collect())
}

/// Says whether a snapshot is there.
async fn snapshot(calls: &Namespaced, key: &str) -> Result<&'static str, Status> {
    let stat = calls
        .snapshots()
        .stat(StatSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: key.to_owned(),
        })
        .await;
    match stat {
        Ok(_) => Ok("there"),
        Err(status) if status.code() == Code::NotFound => Ok("gone"),
        Err(status) => Err(status),
    }
}

/// Waits for a condition, a millisecond at a time. On the fake's paused
/// clock the awaited tasks' timers fire, and no time passes on the wall.
/// Against a real containerd each wait is on the wall clock.
async fn until(mut condition: impl FnMut() -> bool) {
    while !condition() {
        sleep(Duration::from_millis(1)).await;
    }
}

/// Waits until a follower says it is live. A follower that says it lost its
/// subscription first is an error.
async fn live(followed: &mut Receiver<Followed>) -> Result<(), String> {
    loop {
        match followed.recv().await {
            Some(Followed::Live) => return Ok(()),
            Some(Followed::Event(_)) => {}
            Some(Followed::Lost(reason)) => return Err(format!("lost: {reason}")),
            None => return Err("the follower ended".to_owned()),
        }
    }
}
