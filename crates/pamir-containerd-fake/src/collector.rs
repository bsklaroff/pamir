//! containerd's garbage collector, run before every call and when a lease
//! is deleted with `sync`.
//!
//! The collector keeps every record that something still names, and removes
//! the rest (containerd's source, `core/metadata/gc.go`). An image's record
//! names its target. A lease names its resources until its end. A container
//! names its snapshot. A blob names other blobs and snapshots by its labels,
//! and a snapshot names its parent. A lease past the end its label gives is
//! removed first, with every record only that lease named.

use std::collections::BTreeSet;

use pamir_image_store::lease::{
    CONTENT_RESOURCE, EXPIRE_LABEL, INGEST_RESOURCE, snapshot_resource,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::state::{Labels, Namespace, SNAPSHOTTER, State};

/// The label that names a blob. A label that goes on from it with `.` or
/// `/` names one too.
const CONTENT_REFERENCE: &str = "containerd.io/gc.ref.content";

/// The start of a label that names a snapshot. The snapshotter's name
/// follows it, and the name ends at the label's end or at a `/`.
const SNAPSHOT_REFERENCE: &str = "containerd.io/gc.ref.snapshot.";

/// Runs the collector over every namespace, at a time a test gives in
/// nanoseconds since the Unix epoch. A blob's bytes stay while a namespace
/// holds the blob.
pub(crate) fn collect(state: &mut State, now: i128) {
    for namespace in state.namespaces.values_mut() {
        collect_namespace(namespace, now);
    }
    let held: BTreeSet<String> = state
        .namespaces
        .values()
        .flat_map(|namespace| namespace.content.keys().cloned())
        .collect();
    state.blobs.retain(|digest, _| held.contains(digest));
}

/// Returns `true` if a label names a blob.
fn names_blob(label: &str) -> bool {
    label
        .strip_prefix(CONTENT_REFERENCE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '/']))
}

/// Returns `true` if a label names a snapshot of the fake's snapshotter.
fn names_snapshot(label: &str) -> bool {
    label
        .strip_prefix(SNAPSHOT_REFERENCE)
        .is_some_and(|rest| rest.split('/').next() == Some(SNAPSHOTTER))
}

/// The blobs and the snapshots a record's labels name.
fn named(labels: &Labels, blobs: &mut Vec<String>, snapshots: &mut Vec<String>) {
    for (label, value) in labels {
        if names_blob(label) {
            blobs.push(value.clone());
        } else if names_snapshot(label) {
            snapshots.push(value.clone());
        }
    }
}

/// Reads a lease's end, RFC 3339, as nanoseconds since the Unix epoch.
/// containerd reads it with Go's `time.Parse`, and Go takes a few forms beside
/// the ones RFC 3339 defines. The fake refuses a lease with an end it cannot
/// read as unimplemented, so each lease it keeps has an end that reads.
pub(crate) fn end(text: &str) -> Option<i128> {
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp_nanos)
}

fn collect_namespace(namespace: &mut Namespace, now: i128) {
    // A lease past its end is gone (containerd's source,
    // `core/metadata/gc.go`).
    namespace.leases.retain(|_, lease| {
        lease
            .labels
            .get(EXPIRE_LABEL)
            .and_then(|text| end(text))
            .is_none_or(|end| end >= now)
    });

    let snapshot_resource = snapshot_resource(SNAPSHOTTER);
    let mut blobs: Vec<String> = Vec::new();
    let mut snapshots: Vec<String> = Vec::new();
    let mut uploads = BTreeSet::new();
    for image in namespace.images.values() {
        blobs.extend(image.target.as_ref().map(|target| target.digest.clone()));
        named(&image.labels, &mut blobs, &mut snapshots);
    }
    for lease in namespace.leases.values() {
        for (resource, id) in &lease.resources {
            if resource == CONTENT_RESOURCE {
                blobs.push(id.clone());
            } else if resource == INGEST_RESOURCE {
                uploads.insert(id.clone());
            } else if *resource == snapshot_resource {
                snapshots.push(id.clone());
            }
        }
    }
    for container in namespace.containers.values() {
        if container.snapshotter == SNAPSHOTTER {
            snapshots.push(container.snapshot_key.clone());
        }
        named(&container.labels, &mut blobs, &mut snapshots);
    }

    let mut kept_blobs = BTreeSet::new();
    let mut kept_snapshots = BTreeSet::new();
    // A blob names snapshots and a snapshot names blobs, so both lists are
    // followed until neither has a record left.
    loop {
        if let Some(digest) = blobs.pop() {
            if let Some(held) = namespace.content.get(&digest)
                && kept_blobs.insert(digest)
            {
                named(&held.labels, &mut blobs, &mut snapshots);
            }
        } else if let Some(key) = snapshots.pop() {
            if let Some(snapshot) = namespace.snapshots.get(&key)
                && kept_snapshots.insert(key)
            {
                snapshots.push(snapshot.parent.clone());
                named(&snapshot.labels, &mut blobs, &mut snapshots);
            }
        } else {
            break;
        }
    }

    namespace
        .content
        .retain(|digest, _| kept_blobs.contains(digest));
    namespace
        .snapshots
        .retain(|key, _| kept_snapshots.contains(key));
    let removed: Vec<String> = namespace
        .uploads
        .iter()
        .filter(|(reference, upload)| !upload.expires && !uploads.contains(*reference))
        .map(|(reference, _)| reference.clone())
        .collect();
    for reference in removed {
        if let Some(writer) = namespace
            .uploads
            .remove(&reference)
            .and_then(|upload| upload.writer)
        {
            namespace.orphaned.insert(reference, writer);
        }
    }
}
