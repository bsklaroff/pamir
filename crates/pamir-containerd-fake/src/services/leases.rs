//! Leases, each with its labels and the resources it holds.

use pamir_containerd::api::containerd::services::leases::v1::{
    AddResourceRequest, CreateRequest, CreateResponse, DeleteRequest, DeleteResourceRequest, Lease,
    ListRequest, ListResourcesRequest, ListResourcesResponse, ListResponse, Resource,
    leases_server::Leases,
};
use pamir_image_store::lease::{EXPIRE_LABEL, snapshot_resource};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::{
    collector::end,
    filter::{Filters, label},
    state::{Lease as LeaseRecord, SNAPSHOTTER, stored, unserved},
};

fn not_found(id: &str) -> Status {
    Status::not_found(format!("lease {id}: not found"))
}

/// Reads the resource a call takes off a lease: a snapshot of the fake's one
/// snapshotter, the one kind a call takes off. Any other is unimplemented.
fn resource(resource: Option<Resource>) -> Result<(String, String), Status> {
    let resource = resource.unwrap_or_default();
    if resource.r#type != snapshot_resource(SNAPSHOTTER) {
        return Err(Status::unimplemented(
            "the fake takes a snapshot alone off a lease",
        ));
    }
    Ok((resource.r#type, resource.id))
}

#[async_trait]
impl Leases for Service {
    /// Makes a lease. containerd makes an id for a lease asked for with
    /// none, and the fake makes none.
    async fn create(
        &self,
        request: Request<CreateRequest>,
    ) -> Result<Response<CreateResponse>, Status> {
        let called = self.0.enter(&request);
        let request = request.into_inner();
        if request.id.is_empty() {
            return Err(Status::unimplemented("the fake makes no lease's id"));
        }
        let namespace = called.namespace()?;
        if request
            .labels
            .get(EXPIRE_LABEL)
            .is_some_and(|text| end(text).is_none())
        {
            return Err(Status::unimplemented(
                "the fake reads a lease's end as RFC 3339 alone",
            ));
        }
        let labels = stored(&request.labels);
        let mut state = self.0.lock();
        let created_at = state.now();
        let namespace = state.namespace_mut(namespace);
        namespace.exists = true;
        let leases = &mut namespace.leases;
        if leases.contains_key(&request.id) {
            return Err(Status::already_exists(format!(
                "lease {}: already exists",
                request.id
            )));
        }
        leases.insert(
            request.id.clone(),
            LeaseRecord {
                labels: labels.clone(),
                created_at,
                ..LeaseRecord::default()
            },
        );
        Ok(Response::new(CreateResponse {
            lease: Some(Lease {
                id: request.id,
                created_at: Some(created_at),
                labels,
            }),
        }))
    }

    /// Deletes a lease. A call with `sync` returns once the collector has
    /// run (containerd's source, `plugins/leases/local.go`).
    async fn delete(&self, request: Request<DeleteRequest>) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let request = request.into_inner();
        self.0
            .lock()
            .namespaces
            .get_mut(namespace)
            .and_then(|namespace| namespace.leases.remove(&request.id))
            .ok_or_else(|| not_found(&request.id))?;
        // A call with `sync` needs nothing more: the collector runs before
        // the next call.
        Ok(Response::new(()))
    }

    async fn list(&self, request: Request<ListRequest>) -> Result<Response<ListResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let filters = Filters::parse(&request.into_inner().filters, &["id", "labels"])?;
        let state = self.0.lock();
        let leases = state
            .namespace(namespace)
            .into_iter()
            .flat_map(|namespace| &namespace.leases)
            .filter(|(id, lease)| {
                filters.matches(|path| match path {
                    [field, ..] if field == "id" => Some((*id).clone()),
                    [field, ..] if field == "labels" => label(&lease.labels, path),
                    _ => None,
                })
            })
            .map(|(id, lease)| Lease {
                id: id.clone(),
                created_at: Some(lease.created_at),
                labels: lease.labels.clone(),
            })
            .collect();
        Ok(Response::new(ListResponse { leases }))
    }

    async fn add_resource(
        &self,
        _request: Request<AddResourceRequest>,
    ) -> Result<Response<()>, Status> {
        unserved()
    }

    async fn delete_resource(
        &self,
        request: Request<DeleteResourceRequest>,
    ) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let request = request.into_inner();
        let mut state = self.0.lock();
        let lease = state
            .namespaces
            .get_mut(namespace)
            .and_then(|namespace| namespace.leases.get_mut(&request.id))
            .ok_or_else(|| not_found(&request.id))?;
        lease.resources.remove(&resource(request.resource)?);
        Ok(Response::new(()))
    }

    async fn list_resources(
        &self,
        request: Request<ListResourcesRequest>,
    ) -> Result<Response<ListResourcesResponse>, Status> {
        let called = self.0.enter(&request);
        let id = request.into_inner().id;
        let state = self.0.lock();
        let lease = state
            .namespace(called.namespace()?)
            .and_then(|namespace| namespace.leases.get(&id))
            .ok_or_else(|| not_found(&id))?;
        let resources = lease
            .resources
            .iter()
            .map(|(resource_type, id)| Resource {
                id: id.clone(),
                r#type: resource_type.clone(),
            })
            .collect();
        Ok(Response::new(ListResourcesResponse { resources }))
    }
}
