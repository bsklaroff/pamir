//! Finding whether containerd has a namespace.
//!
//! containerd answers a question about one namespace the same way whether
//! the namespace exists with no label or does not exist: with success and no
//! labels (containerd's source, `core/metadata/namespaces.go`, `Labels`).
//! Only its listing of namespaces tells the two apart.

use std::collections::BTreeMap;

use pamir_image_store::namespace::ContainerdNamespace;
use tonic::Status;

use crate::{api::containerd::services::namespaces::v1::ListNamespacesRequest, client::Containerd};

/// Finds a namespace in containerd's listing. The answer is the namespace's
/// labels, or `None` where the listing does not name it.
/// [`pamir_image_store::namespace::take_up`] decides from this answer.
pub async fn found(
    containerd: &Containerd,
    namespace: &ContainerdNamespace,
) -> Result<Option<BTreeMap<String, String>>, Status> {
    let listed = containerd
        .namespaces()
        .list(ListNamespacesRequest::default())
        .await?
        .into_inner()
        .namespaces;
    Ok(listed
        .into_iter()
        .find(|listed| listed.name == namespace.as_str())
        .map(|listed| listed.labels.into_iter().collect()))
}
