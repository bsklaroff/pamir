//! The service that writes a layer out into a snapshot.

use pamir_containerd::api::containerd::{
    services::diff::v1::{
        ApplyRequest, ApplyResponse, DiffRequest, DiffResponse, diff_server::Diff,
    },
    types::Descriptor,
};
use pamir_image_store::record::Digest;
use tonic::{Code, Request, Response, Status, async_trait};

use super::Service;
use crate::{
    layer::{readable, uncompressed},
    state::{size, unserved},
};

/// The media type of a layer's uncompressed bytes.
const UNCOMPRESSED_LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

#[async_trait]
impl Diff for Service {
    /// Reads a layer as containerd's differ does, and answers with the
    /// descriptor of its uncompressed bytes, the tar archive (containerd's
    /// source, `core/diff/apply/apply.go`). The layer has to be a blob its
    /// namespace holds. The fake writes no file of the archive out.
    ///
    /// containerd reads the layer inside a callback of the snapshot's mount,
    /// and the callback's failure names the directory (`core/mount/temp.go`,
    /// `WithTempMount`). It does so for a bind mount, and in a user
    /// namespace, as the rig runs it. A media type with no reader is refused
    /// before the mount.
    async fn apply(
        &self,
        request: Request<ApplyRequest>,
    ) -> Result<Response<ApplyResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace_name = called.namespace()?;
        let request = request.into_inner();
        let mount = request
            .mounts
            .first()
            .map(|mount| mount.source.clone())
            .unwrap_or_default();
        let layer = request
            .diff
            .ok_or_else(|| Status::invalid_argument("diff required"))?;
        let blob = {
            let state = self.0.lock();
            let held = state
                .namespace(namespace_name)
                .is_some_and(|namespace| namespace.content.contains_key(&layer.digest));
            state
                .blobs
                .get(&layer.digest)
                .filter(|_| held)
                .cloned()
                .ok_or_else(|| {
                    Status::not_found(format!("content digest {}: not found", layer.digest))
                })?
        };
        let reading = readable(&layer.media_type)?;
        let archive = uncompressed(reading, &blob).map_err(|status| {
            if status.code() == Code::Unknown {
                Status::unknown(format!(
                    "mount callback failed on {mount}: {}",
                    status.message()
                ))
            } else {
                status
            }
        })?;
        Ok(Response::new(ApplyResponse {
            applied: Some(Descriptor {
                media_type: UNCOMPRESSED_LAYER.to_owned(),
                digest: Digest::of(&archive).to_string(),
                size: size(archive.len()),
                ..Descriptor::default()
            }),
        }))
    }

    async fn diff(&self, _request: Request<DiffRequest>) -> Result<Response<DiffResponse>, Status> {
        unserved()
    }
}
