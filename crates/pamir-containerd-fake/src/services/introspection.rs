//! containerd's account of its plugins, and where they keep their stores.

use std::{collections::HashMap, path::Path};

use pamir_containerd::api::{
    containerd::services::introspection::v1::{
        Plugin, PluginInfoRequest, PluginInfoResponse, PluginsRequest, PluginsResponse,
        ServerResponse, introspection_server::Introspection,
    },
    google::rpc::Status as RpcStatus,
};
use tonic::{Code, Request, Response, Status, async_trait};

use super::Service;
use crate::state::{SNAPSHOTTER, unserved};

#[async_trait]
impl Introspection for Service {
    /// Lists the three plugins Pamir reads: the content store and the
    /// snapshotter, each with the directory it keeps, and the metadata
    /// store, with the way content is shared between namespaces
    /// (containerd's source, `plugins/content/local/plugin`,
    /// `plugins/snapshots/overlay/plugin`, and `plugins/metadata`).
    ///
    /// The list also holds the device-mapper snapshotter, as one that did
    /// not load. containerd loads no device-mapper snapshotter unless its
    /// config names a pool for it. containerd lists a plugin that did not
    /// load with the reason.
    async fn plugins(
        &self,
        request: Request<PluginsRequest>,
    ) -> Result<Response<PluginsResponse>, Status> {
        self.0.enter(&request);
        if !request.into_inner().filters.is_empty() {
            return Err(Status::unimplemented(
                "the fake lists plugins with no filter",
            ));
        }
        let plugin = |plugin_type: &str, id: &str, export: &str, value: String| Plugin {
            r#type: plugin_type.to_owned(),
            id: id.to_owned(),
            exports: HashMap::from([(export.to_owned(), value)]),
            ..Plugin::default()
        };
        let root = |path: &Path| path.to_string_lossy().into_owned();
        let plugins = [
            plugin(
                "io.containerd.content.v1",
                "content",
                "root",
                root(&self.0.content_root),
            ),
            plugin(
                "io.containerd.snapshotter.v1",
                SNAPSHOTTER,
                "root",
                root(&self.0.snapshots_root),
            ),
            plugin(
                "io.containerd.metadata.v1",
                "bolt",
                "policy",
                "shared".to_owned(),
            ),
            // containerd's source, `plugins/snapshots/devmapper/plugin`.
            Plugin {
                r#type: "io.containerd.snapshotter.v1".to_owned(),
                id: "devmapper".to_owned(),
                init_err: Some(RpcStatus {
                    code: i32::from(Code::Unknown),
                    message: "devmapper not configured: skip plugin".to_owned(),
                    details: Vec::new(),
                }),
                ..Plugin::default()
            },
        ]
        .into();
        Ok(Response::new(PluginsResponse { plugins }))
    }

    async fn server(&self, _request: Request<()>) -> Result<Response<ServerResponse>, Status> {
        unserved()
    }

    async fn plugin_info(
        &self,
        _request: Request<PluginInfoRequest>,
    ) -> Result<Response<PluginInfoResponse>, Status> {
        unserved()
    }
}
