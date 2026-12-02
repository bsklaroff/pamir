//! containerd's version. Neither Pamir's code nor a test against both
//! backends asks containerd for it, so the fake serves none.

use pamir_containerd::api::containerd::services::version::v1::{
    VersionResponse, version_server::Version,
};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::state::unserved;

#[async_trait]
impl Version for Service {
    async fn version(&self, _request: Request<()>) -> Result<Response<VersionResponse>, Status> {
        unserved()
    }
}
