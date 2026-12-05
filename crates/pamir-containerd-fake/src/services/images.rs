//! Image records, by name.

use pamir_containerd::api::containerd::services::images::v1::{
    CreateImageRequest, CreateImageResponse, DeleteImageRequest, GetImageRequest, GetImageResponse,
    Image, ImageCreate, ListImagesRequest, ListImagesResponse, UpdateImageRequest,
    UpdateImageResponse, images_server::Images,
};
use pamir_image_store::lease::EXPIRE_LABEL;
use tonic::{Request, Response, Status, async_trait};

use super::{Service, valid_digest};
use crate::state::{go_quote, labels, stored, unserved};

/// Checks a record as containerd does before it stores one
/// (containerd's source, `core/metadata/images.go`, `validateImage`).
fn validate(image: &Image) -> Result<(), Status> {
    labels("image", &image.labels)?;
    let target = image.target.clone().unwrap_or_default();
    if !valid_digest(&target.digest) {
        return Err(Status::invalid_argument(format!(
            "the target's digest {} is invalid",
            target.digest
        )));
    }
    if target.size <= 0 {
        return Err(Status::invalid_argument("the target's size is not above 0"));
    }
    if target.media_type.is_empty() {
        return Err(Status::invalid_argument("the target has no media type"));
    }
    Ok(())
}

#[async_trait]
impl Images for Service {
    async fn get(
        &self,
        request: Request<GetImageRequest>,
    ) -> Result<Response<GetImageResponse>, Status> {
        let called = self.0.enter(&request);
        let name = request.into_inner().name;
        let state = self.0.lock();
        let image = state
            .namespace(called.namespace()?)
            .and_then(|namespace| namespace.images.get(&name))
            .ok_or_else(|| {
                // containerd's source, `core/metadata/images.go`, `Get`.
                Status::not_found(format!(
                    "image {quoted_name}: not found",
                    quoted_name = go_quote(&name)
                ))
            })?;
        Ok(Response::new(GetImageResponse {
            image: Some(image.clone()),
        }))
    }

    async fn list(
        &self,
        request: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        if !request.into_inner().filters.is_empty() {
            return Err(Status::unimplemented(
                "the fake lists images with no filter",
            ));
        }
        let state = self.0.lock();
        let images = state
            .namespace(namespace)
            .into_iter()
            .flat_map(|namespace| namespace.images.values())
            .cloned()
            .collect();
        Ok(Response::new(ListImagesResponse { images }))
    }

    /// Stores a record. containerd puts an image on the call's lease only
    /// where the image has an end of its own (`containerd.io/gc.expire`),
    /// and its collector then removes the image after that end. The fake
    /// keeps no such image.
    async fn create(
        &self,
        request: Request<CreateImageRequest>,
    ) -> Result<Response<CreateImageResponse>, Status> {
        let called = self.0.enter(&request);
        let mut image = request.into_inner().image.unwrap_or_default();
        if image.name.is_empty() {
            return Err(Status::invalid_argument("the image has no name"));
        }
        let namespace = called.namespace()?;
        validate(&image)?;
        if image.labels.contains_key(EXPIRE_LABEL) {
            return Err(Status::unimplemented(
                "the fake keeps no image that expires",
            ));
        }
        image.labels = stored(&image.labels);
        if let Some(target) = &mut image.target {
            target.annotations = stored(&target.annotations);
        }
        let mut state = self.0.lock();
        let created_at = state.now();
        let records = state.namespace_mut(namespace);
        records.exists = true;
        if records.images.contains_key(&image.name) {
            return Err(Status::already_exists(format!(
                "image {}: already exists",
                image.name
            )));
        }
        image.created_at = Some(created_at);
        image.updated_at = image.created_at;
        records.images.insert(image.name.clone(), image.clone());
        state.publish_message(
            namespace,
            "/images/create",
            "containerd.services.images.v1.ImageCreate",
            &ImageCreate {
                name: image.name.clone(),
                labels: image.labels.clone(),
            },
        );
        Ok(Response::new(CreateImageResponse { image: Some(image) }))
    }

    async fn update(
        &self,
        _request: Request<UpdateImageRequest>,
    ) -> Result<Response<UpdateImageResponse>, Status> {
        unserved()
    }

    /// Removes a record. The collector runs before the next call, so a call
    /// with `sync` needs nothing more.
    async fn delete(&self, request: Request<DeleteImageRequest>) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace = called.namespace()?;
        let request = request.into_inner();
        let name = request.name;
        if request
            .target
            .is_some_and(|target| !target.digest.is_empty())
        {
            return Err(Status::unimplemented(
                "the fake deletes an image with no target named",
            ));
        }
        let not_found = || Status::not_found(format!("image {name}: not found"));
        let mut state = self.0.lock();
        state
            .namespaces
            .get_mut(namespace)
            .and_then(|records| records.images.remove(&name))
            .ok_or_else(not_found)?;
        Ok(Response::new(()))
    }
}
