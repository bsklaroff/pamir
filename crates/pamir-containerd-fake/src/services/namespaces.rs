//! containerd's namespaces, each a name and its labels.

use pamir_containerd::api::containerd::services::namespaces::v1::{
    CreateNamespaceRequest, CreateNamespaceResponse, DeleteNamespaceRequest, GetNamespaceRequest,
    GetNamespaceResponse, ListNamespacesRequest, ListNamespacesResponse, Namespace,
    UpdateNamespaceRequest, UpdateNamespaceResponse, namespaces_server::Namespaces,
};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::state::{go_quote, identifier, labels, stored, unserved};

#[async_trait]
impl Namespaces for Service {
    /// Gives a namespace's labels. A namespace containerd does not have is
    /// answered as one with no labels, and not as missing (containerd's
    /// source, `core/metadata/namespaces.go`, `Labels`). Only the listing
    /// tells the two apart.
    async fn get(
        &self,
        request: Request<GetNamespaceRequest>,
    ) -> Result<Response<GetNamespaceResponse>, Status> {
        self.0.enter(&request);
        let name = request.into_inner().name;
        let labels = self
            .0
            .lock()
            .namespace(&name)
            .map(|namespace| namespace.labels.clone())
            .unwrap_or_default();
        Ok(Response::new(GetNamespaceResponse {
            namespace: Some(Namespace { name, labels }),
        }))
    }

    async fn list(
        &self,
        request: Request<ListNamespacesRequest>,
    ) -> Result<Response<ListNamespacesResponse>, Status> {
        self.0.enter(&request);
        let namespaces = self
            .0
            .lock()
            .namespaces
            .iter()
            .filter(|(_, namespace)| namespace.exists)
            .map(|(name, namespace)| Namespace {
                name: name.clone(),
                labels: namespace.labels.clone(),
            })
            .collect();
        Ok(Response::new(ListNamespacesResponse { namespaces }))
    }

    /// Makes a namespace. containerd stores no label with an empty value
    /// (`core/metadata/namespaces.go`, `SetLabel`), and still answers and
    /// publishes the labels as the call gave them
    /// (`plugins/services/namespaces/local.go`).
    async fn create(
        &self,
        request: Request<CreateNamespaceRequest>,
    ) -> Result<Response<CreateNamespaceResponse>, Status> {
        self.0.enter(&request);
        let namespace = request
            .into_inner()
            .namespace
            .ok_or_else(|| Status::invalid_argument("namespace required"))?;
        identifier(&namespace.name)?;
        labels("namespace", &namespace.labels)?;
        let mut state = self.0.lock();
        if state
            .namespace(&namespace.name)
            .is_some_and(|existing| existing.exists)
        {
            return Err(Status::already_exists(format!(
                "namespace {}: already exists",
                go_quote(&namespace.name)
            )));
        }
        let made = state.namespace_mut(&namespace.name);
        made.exists = true;
        made.labels = stored(&namespace.labels);
        Ok(Response::new(CreateNamespaceResponse {
            namespace: Some(namespace),
        }))
    }

    async fn update(
        &self,
        _request: Request<UpdateNamespaceRequest>,
    ) -> Result<Response<UpdateNamespaceResponse>, Status> {
        unserved()
    }

    async fn delete(
        &self,
        _request: Request<DeleteNamespaceRequest>,
    ) -> Result<Response<()>, Status> {
        unserved()
    }
}
