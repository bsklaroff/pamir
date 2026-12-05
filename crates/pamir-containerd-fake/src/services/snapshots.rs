//! Snapshots.
//!
//! The fake mounts nothing and unpacks nothing. It keeps each snapshot's
//! key, its parent, and whether it is committed. containerd's garbage
//! collector and a caller's next call read no more than that.

use std::pin::Pin;

use pamir_containerd::api::containerd::{
    services::snapshots::v1::{
        CleanupRequest, CommitSnapshotRequest, Info, Kind, ListSnapshotsRequest,
        ListSnapshotsResponse, MountsRequest, MountsResponse, PrepareSnapshotRequest,
        PrepareSnapshotResponse, RemoveSnapshotRequest, StatSnapshotRequest, StatSnapshotResponse,
        UpdateSnapshotRequest, UpdateSnapshotResponse, UsageRequest, UsageResponse,
        ViewSnapshotRequest, ViewSnapshotResponse, snapshots_server::Snapshots,
    },
    types::Mount,
};
use pamir_image_store::lease::snapshot_resource;
use tokio_stream::Stream;
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::state::{Snapshot, go_quote, labels, snapshotter, stored, unserved};

fn not_found(key: &str) -> Status {
    Status::not_found(format!("snapshot {key} does not exist"))
}

fn already_exists(key: &str) -> Status {
    Status::already_exists(format!(
        "snapshot {quoted_key}: already exists",
        quoted_key = go_quote(key)
    ))
}

#[async_trait]
impl Snapshots for Service {
    /// Makes an active snapshot over a committed parent. A key that is
    /// already there is refused, and the snapshot it names is still put on
    /// the caller's lease (containerd's source, `core/metadata/snapshot.go`).
    /// The mounts name a directory under the fake's snapshots, and nothing
    /// is there.
    async fn prepare(
        &self,
        request: Request<PrepareSnapshotRequest>,
    ) -> Result<Response<PrepareSnapshotResponse>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        snapshotter(&request.snapshotter)?;
        let namespace_name = called.namespace()?;
        labels("info", &request.labels)?;
        let resource = snapshot_resource(&request.snapshotter);
        let mut state = self.0.lock();
        let namespace = state.namespace_mut(namespace_name);
        if namespace.snapshots.contains_key(&request.key) {
            namespace.lease(&called, &resource, &request.key)?;
            return Err(already_exists(&request.key));
        }
        if !request.parent.is_empty() {
            let parent = namespace.snapshots.get(&request.parent).ok_or_else(|| {
                Status::not_found(format!("parent snapshot {} does not exist", request.parent))
            })?;
            if !parent.committed {
                return Err(Status::unimplemented(
                    "the fake prepares a snapshot over a committed parent alone",
                ));
            }
        }
        namespace.lease(&called, &resource, &request.key)?;
        namespace.exists = true;
        namespace.snapshots.insert(
            request.key.clone(),
            Snapshot {
                parent: request.parent,
                committed: false,
                labels: stored(&request.labels),
            },
        );
        let mount = Mount {
            r#type: "bind".to_owned(),
            source: self
                .0
                .snapshots_root
                .join(&request.key)
                .to_string_lossy()
                .into_owned(),
            options: vec!["rw".to_owned(), "rbind".to_owned()],
            ..Mount::default()
        };
        Ok(Response::new(PrepareSnapshotResponse {
            mounts: vec![mount],
        }))
    }

    async fn view(
        &self,
        _request: Request<ViewSnapshotRequest>,
    ) -> Result<Response<ViewSnapshotResponse>, Status> {
        unserved()
    }

    async fn mounts(
        &self,
        _request: Request<MountsRequest>,
    ) -> Result<Response<MountsResponse>, Status> {
        unserved()
    }

    /// Commits an active snapshot under a name. A name that is already
    /// there is refused, and the snapshot it names is still put on the
    /// caller's lease: containerd keeps that lease's change as it refuses
    /// (containerd's source, `core/metadata/snapshot.go`, `Commit`). Two
    /// unpacks of one image meet that way.
    async fn commit(
        &self,
        request: Request<CommitSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        snapshotter(&request.snapshotter)?;
        let namespace_name = called.namespace()?;
        if !request.parent.is_empty() {
            return Err(Status::unimplemented(
                "the fake commits a snapshot onto no other parent",
            ));
        }
        labels("info", &request.labels)?;
        let resource = snapshot_resource(&request.snapshotter);
        let mut state = self.0.lock();
        let namespace = state.namespace_mut(namespace_name);
        namespace.leased(&called)?;
        if namespace.snapshots.contains_key(&request.name) {
            namespace.lease(&called, &resource, &request.name)?;
            return Err(already_exists(&request.name));
        }
        let active = namespace
            .snapshots
            .get(&request.key)
            .ok_or_else(|| not_found(&request.key))?;
        if active.committed {
            return Err(Status::unimplemented(
                "the fake commits an active snapshot alone",
            ));
        }
        let parent = active.parent.clone();
        namespace.lease(&called, &resource, &request.name)?;
        namespace.snapshots.remove(&request.key);
        namespace.snapshots.insert(
            request.name,
            Snapshot {
                parent,
                committed: true,
                labels: stored(&request.labels),
            },
        );
        namespace.unlease(&called, &resource, &request.key);
        Ok(Response::new(()))
    }

    async fn remove(
        &self,
        _request: Request<RemoveSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn stat(
        &self,
        request: Request<StatSnapshotRequest>,
    ) -> Result<Response<StatSnapshotResponse>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        snapshotter(&request.snapshotter)?;
        let state = self.0.lock();
        let snapshot = state
            .namespace(called.namespace()?)
            .and_then(|namespace| namespace.snapshots.get(&request.key))
            .ok_or_else(|| not_found(&request.key))?;
        let kind = if snapshot.committed {
            Kind::Committed
        } else {
            Kind::Active
        };
        Ok(Response::new(StatSnapshotResponse {
            info: Some(Info {
                name: request.key,
                parent: snapshot.parent.clone(),
                kind: kind.into(),
                labels: snapshot.labels.clone(),
                ..Info::default()
            }),
        }))
    }

    async fn update(
        &self,
        _request: Request<UpdateSnapshotRequest>,
    ) -> Result<Response<UpdateSnapshotResponse>, Status> {
        unserved()
    }

    type ListStream = Pin<Box<dyn Stream<Item = Result<ListSnapshotsResponse, Status>> + Send>>;

    async fn list(
        &self,
        _request: Request<ListSnapshotsRequest>,
    ) -> Result<Response<Self::ListStream>, Status> {
        unserved()
    }

    async fn usage(
        &self,
        _request: Request<UsageRequest>,
    ) -> Result<Response<UsageResponse>, Status> {
        unserved()
    }

    async fn cleanup(&self, _request: Request<CleanupRequest>) -> Result<Response<()>, Status> {
        unserved()
    }
}
