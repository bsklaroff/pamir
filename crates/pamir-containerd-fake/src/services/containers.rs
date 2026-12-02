//! The records of containers. containerd keeps a container's record and its
//! task apart, and deletes a record whose task still exists. Pamir therefore
//! deletes a task first.

use std::pin::Pin;

use pamir_containerd::api::containerd::services::containers::v1::{
    Container, CreateContainerRequest, CreateContainerResponse, DeleteContainerRequest,
    GetContainerRequest, GetContainerResponse, ListContainerMessage, ListContainersRequest,
    ListContainersResponse, UpdateContainerRequest, UpdateContainerResponse,
    containers_server::Containers,
};
use tokio_stream::{Stream, iter};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::{
    filter::Filters,
    state::{identifier, labels, stored, unserved},
};

/// Checks a record as containerd does before it stores one, and gives the
/// refusal's reason (containerd's source, `core/metadata/containers.go`,
/// `validateContainer`).
fn validate(container: &Container) -> Result<(), String> {
    identifier(&container.id)
        .map_err(|status| format!("the container's id: {}", status.message()))?;
    labels("containers", &container.labels).map_err(|status| status.message().to_owned())?;
    if container
        .runtime
        .as_ref()
        .is_none_or(|runtime| runtime.name.is_empty())
    {
        return Err("the container names no runtime".to_owned());
    }
    if !container.snapshot_key.is_empty() && container.snapshotter.is_empty() {
        return Err("the container names a snapshot and no snapshotter".to_owned());
    }
    Ok(())
}

#[async_trait]
impl Containers for Service {
    async fn get(
        &self,
        _request: Request<GetContainerRequest>,
    ) -> Result<Response<GetContainerResponse>, Status> {
        unserved()
    }

    async fn list(
        &self,
        _request: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        unserved()
    }

    type ListStreamStream =
        Pin<Box<dyn Stream<Item = Result<ListContainerMessage, Status>> + Send>>;

    async fn list_stream(
        &self,
        request: Request<ListContainersRequest>,
    ) -> Result<Response<Self::ListStreamStream>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let filters = Filters::parse(&request.into_inner().filters, &["id"])?;
        let state = self.0.lock();
        let messages: Vec<_> = state
            .namespace(namespace)
            .into_iter()
            .flat_map(|namespace| namespace.containers.values())
            .filter(|container| {
                filters.matches(|path| match path {
                    [field] if field == "id" => Some(container.id.clone()),
                    _ => None,
                })
            })
            .map(|container| {
                Ok(ListContainerMessage {
                    container: Some(container.clone()),
                })
            })
            .collect();
        Ok(Response::new(Box::pin(iter(messages))))
    }

    async fn create(
        &self,
        request: Request<CreateContainerRequest>,
    ) -> Result<Response<CreateContainerResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let mut container = request
            .into_inner()
            .container
            .ok_or_else(|| Status::invalid_argument("container required"))?;
        if container.spec.is_none() || !container.extensions.is_empty() {
            return Err(Status::unimplemented(
                "the fake makes no container without a spec, or with extensions",
            ));
        }
        validate(&container).map_err(|reason| {
            Status::invalid_argument(format!("create container failed validation: {reason}"))
        })?;
        let mut state = self.0.lock();
        if state
            .namespace(namespace)
            .is_some_and(|namespace| namespace.containers.contains_key(&container.id))
        {
            return Err(Status::already_exists(format!(
                "container {}: already exists",
                container.id
            )));
        }
        container.labels = stored(&container.labels);
        container.created_at = Some(state.now());
        container.updated_at = container.created_at;
        let namespace = state.namespace_mut(namespace);
        namespace.exists = true;
        namespace
            .containers
            .insert(container.id.clone(), container.clone());
        Ok(Response::new(CreateContainerResponse {
            container: Some(container),
        }))
    }

    async fn update(
        &self,
        _request: Request<UpdateContainerRequest>,
    ) -> Result<Response<UpdateContainerResponse>, Status> {
        unserved()
    }

    /// Deletes a container's record whether or not its task exists, as
    /// containerd's API does.
    async fn delete(
        &self,
        request: Request<DeleteContainerRequest>,
    ) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let id = request.into_inner().id;
        let mut state = self.0.lock();
        state
            .namespace_mut(namespace)
            .containers
            .remove(&id)
            .ok_or_else(|| Status::not_found(format!("container {id}: not found")))?;
        Ok(Response::new(()))
    }
}
