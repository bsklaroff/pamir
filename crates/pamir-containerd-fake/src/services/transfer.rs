//! containerd's transfer service, for the one transfer Pamir asks of it: a pull
//! for linux/amd64 from a registry into the image store, unpacked into
//! overlayfs. The registry is the images a test gave the fake, each as its
//! blobs. The pull follows containerd's own pull
//! (`core/transfer/local/pull.go`, `core/transfer/image/imagestore.go`, and
//! `core/unpack/unpacker.go`). A pull the fake does not model, such as one of
//! an image for another platform, is answered as unimplemented. See
//! `docs/reference/internals/containerd.md`.

use pamir_containerd::api::containerd::{
    services::{
        images::v1::Image,
        transfer::v1::{TransferRequest, transfer_server::Transfer},
    },
    types::{
        Descriptor, Platform as RequestedPlatform,
        transfer::{ImageStore, OciRegistry},
    },
};
use pamir_image_store::{
    lease::{CONTENT_RESOURCE, snapshot_resource},
    manifest::{
        Blob, Form, Platform, chain_keys, collector_labels, diff_ids, is_config_type,
        is_layer_type, read, snapshot_label,
    },
    record::Digest,
};
use prost::{Message, bytes::Bytes};
use prost_types::Any;
use serde_json::{Value, from_slice};
use tonic::{Request, Response, Status, async_trait};

use super::Service;
use crate::{
    layer::{readable, uncompressed},
    state::{Called, Held, Labels, SNAPSHOTTER, Snapshot, State, go_quote, size, stored},
};

/// The label containerd gives a layer for its uncompressed digest.
const UNCOMPRESSED_LABEL: &str = "containerd.io/uncompressed";

/// The label containerd gives a snapshot it unpacked for its chain's key.
const SNAPSHOT_REF_LABEL: &str = "containerd.io/snapshot.ref";

/// The label containerd gives a snapshot it unpacked for its layer's diff
/// id.
const SNAPSHOT_DIFF_ID_LABEL: &str = "containerd.io/snapshot/diff-id";

/// The label containerd gives a snapshot it unpacked for the key of the
/// snapshot below it.
const SNAPSHOT_PARENT_LABEL: &str = "containerd.io/snapshot/parent-chain-id";

/// Reads one of a transfer's two ends. Each end travels as a message of any
/// type, with the type's name beside it. containerd knows a type by its
/// bare name alone, and has no transfer for any other.
fn end<T: Message + Default>(any: Option<Any>, type_name: &str) -> Result<T, Status> {
    let any = any.filter(|any| any.type_url == type_name).ok_or_else(|| {
        Status::unimplemented(format!("the fake transfers only to or from a {type_name}"))
    })?;
    T::decode(any.value.as_slice()).map_err(|error| Status::invalid_argument(error.to_string()))
}

fn unimplemented(what: &str) -> Status {
    Status::unimplemented(format!("the fake pulls {what}"))
}

/// Returns `true` if a request names linux/amd64 and no more.
fn requested_amd64(platform: &RequestedPlatform) -> bool {
    *platform
        == RequestedPlatform {
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            ..RequestedPlatform::default()
        }
}

/// Returns `true` if an index keeps a child for linux/amd64: one with no
/// platform, or with that platform as images write it. containerd reads
/// linux/amd64 in a few other spellings too. A platform in one of them is
/// unimplemented.
fn kept(platform: Option<&Platform>) -> Result<bool, Status> {
    let Some(platform) = platform else {
        return Ok(true);
    };
    let architecture = platform.architecture.as_str();
    let spelled_otherwise = platform.os != platform.os.to_lowercase()
        || architecture != architecture.to_lowercase()
        || matches!(architecture, "x86_64" | "x86-64");
    if spelled_otherwise {
        return Err(unimplemented(
            "from no index that spells a platform another way",
        ));
    }
    if platform.os != "linux" || architecture != "amd64" {
        return Ok(false);
    }
    if platform.variant == "v1" || !platform.os_features.is_empty() {
        return Err(unimplemented(
            "from no index that names linux/amd64 with v1 or with features",
        ));
    }
    Ok(platform.variant.is_empty())
}

/// One pull, carried out against the fake's records.
struct Pull<'a> {
    state: &'a mut State,
    called: &'a Called,
    namespace: &'a str,
    registry: &'a [Bytes],
}

impl Pull<'_> {
    /// Gives a blob's bytes, and puts the blob on the call's lease. A blob
    /// the namespace holds, or one of the right size another namespace
    /// holds, is not fetched (`core/remotes/handlers.go`,
    /// `core/metadata/content.go`). A lease that is not there is refused in
    /// words that depend on whether the namespace holds the blob.
    fn fetch(
        &mut self,
        digest: &Digest,
        expected_size: u64,
        media_type: &str,
    ) -> Result<Bytes, Status> {
        let held = self
            .state
            .namespace(self.namespace)
            .is_some_and(|namespace| namespace.content.contains_key(digest.as_str()));
        self.state
            .namespace_mut(self.namespace)
            .leased(self.called)
            .map_err(|status| {
                if held {
                    Status::not_found(format!("unable to lease content: {}", status.message()))
                } else {
                    status
                }
            })?;
        let bytes = if held {
            self.state
                .blobs
                .get(digest.as_str())
                .cloned()
                .unwrap_or_default()
        } else {
            if expected_size == 0 {
                // containerd's source, `core/remotes/handlers.go`.
                return Err(Status::invalid_argument(format!(
                    "unable to fetch descriptor ({digest}) which reports content size of \
                     zero: invalid argument"
                )));
            }
            let shared = self
                .state
                .blobs
                .get(digest.as_str())
                .filter(|blob| u64::try_from(blob.len()).ok() == Some(expected_size))
                .cloned();
            let bytes = match shared {
                Some(bytes) => bytes,
                None => self.download(digest, expected_size, media_type)?,
            };
            let now = self.state.now();
            self.state
                .blobs
                .entry(digest.to_string())
                .or_insert_with(|| bytes.clone());
            let namespace = self.state.namespace_mut(self.namespace);
            namespace.exists = true;
            namespace.content.insert(
                digest.to_string(),
                Held {
                    created_at: now,
                    updated_at: now,
                    ..Held::default()
                },
            );
            bytes
        };
        self.state.namespace_mut(self.namespace).lease(
            self.called,
            CONTENT_RESOURCE,
            digest.as_str(),
        )?;
        Ok(bytes)
    }

    /// Fetches a blob from the registry, held to the size its descriptor
    /// names, with containerd's refusals of a blob the registry lacks, of one
    /// that is shorter (`core/content/helpers.go`), and of a layer that is
    /// longer (`core/metadata/content.go`, wrapped in
    /// `core/content/helpers.go`, under the reference
    /// `core/remotes/handlers.go` makes for a layer).
    fn download(
        &self,
        digest: &Digest,
        expected_size: u64,
        media_type: &str,
    ) -> Result<Bytes, Status> {
        let bytes = self
            .registry
            .iter()
            .find(|blob| digest.verifies(blob))
            .cloned()
            .ok_or_else(|| {
                // containerd's source, `core/remotes/docker/fetcher.go`.
                Status::not_found(format!(
                    "failed to copy: httpReadSeeker: failed open: could not fetch content \
                     descriptor {digest} ({media_type}) from remote: not found"
                ))
            })?;
        let found = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if found < expected_size {
            return Err(Status::unknown(format!(
                "short read: expected {expected_size} bytes but got {found}: unexpected EOF"
            )));
        }
        if found > expected_size {
            if !is_layer_type(media_type) {
                return Err(Status::failed_precondition(format!(
                    "blob {digest} is longer than its descriptor says"
                )));
            }
            let reference = go_quote(&format!("layer-{digest}"));
            return Err(Status::failed_precondition(format!(
                "failed commit on ref {reference}: {reference} failed size validation: \
                 {found} != {expected_size}: failed precondition"
            )));
        }
        Ok(bytes)
    }

    /// Gives a blob the namespace holds the labels containerd sets on it. A
    /// label already there of another name stays.
    fn label(&mut self, digest: &Digest, labels: Labels) {
        if let Some(held) = self
            .state
            .namespace_mut(self.namespace)
            .content
            .get_mut(digest.as_str())
        {
            held.labels.extend(stored(&labels));
        }
    }

    /// Unpacks one image's layers into committed snapshots, as containerd's
    /// unpacker does, from the config the pull fetched.
    ///
    /// The fake reads a config Pamir's reader takes, for linux/amd64 and with
    /// layers, and containerd's reader takes more. containerd's applier
    /// hashes each archive with SHA-256, whatever the diff id's algorithm.
    fn unpack(
        &mut self,
        config: &Blob,
        config_bytes: &[u8],
        layers: &[Blob],
    ) -> Result<(), Status> {
        let read = diff_ids(config_bytes)
            .map_err(|_| unimplemented("no image whose config Pamir's reader refuses"))?;
        let platform: Value = from_slice(config_bytes)
            .map_err(|_| unimplemented("no image whose config Pamir's reader refuses"))?;
        let text = |pointer: &str| {
            platform
                .pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        if text("/os") != "linux"
            || text("/architecture") != "amd64"
            || !matches!(text("/rootfs/type"), "" | "layers")
        {
            return Err(unimplemented("no image but a linux/amd64 one of layers"));
        }
        if layers.len() != read.len() {
            return Err(Status::unknown(format!(
                "number of layers and diffIDs don't match: {} != {}",
                layers.len(),
                read.len()
            )));
        }
        let keys = chain_keys(&read);
        let resource = snapshot_resource(SNAPSHOTTER);
        for (place, (layer, (key, diff_id))) in
            layers.iter().zip(keys.iter().zip(&read)).enumerate()
        {
            let below = place.checked_sub(1).and_then(|below| keys.get(below));
            let namespace = self.state.namespace_mut(self.namespace);
            if namespace.snapshots.contains_key(key.as_str()) {
                namespace.lease(self.called, &resource, key.as_str())?;
                continue;
            }
            let blob = self.fetch(&layer.digest, layer.size, &layer.media_type)?;
            let computed = Digest::of(&uncompressed(readable(&layer.media_type)?, &blob)?);
            if computed != *diff_id {
                return Err(Status::unknown(format!(
                    "wrong diff id {} calculated on extraction {}, desc {}",
                    go_quote(computed.as_str()),
                    go_quote(diff_id.as_str()),
                    go_quote(layer.digest.as_str()),
                )));
            }
            let mut labels = Labels::from([
                (SNAPSHOT_REF_LABEL.to_owned(), key.to_string()),
                (SNAPSHOT_DIFF_ID_LABEL.to_owned(), diff_id.to_string()),
            ]);
            if let Some(below) = below {
                labels.insert(SNAPSHOT_PARENT_LABEL.to_owned(), below.to_string());
            }
            let namespace = self.state.namespace_mut(self.namespace);
            namespace.snapshots.insert(
                key.to_string(),
                Snapshot {
                    parent: below.map(Digest::to_string).unwrap_or_default(),
                    committed: true,
                    labels,
                },
            );
            namespace.lease(self.called, &resource, key.as_str())?;
            self.label(
                &layer.digest,
                [(UNCOMPRESSED_LABEL.to_owned(), diff_id.to_string())].into(),
            );
        }
        if let Some(top) = keys.last() {
            self.label(
                &config.digest,
                [(snapshot_label(SNAPSHOTTER), top.to_string())].into(),
            );
        }
        Ok(())
    }
}

#[async_trait]
impl Transfer for Service {
    /// Pulls an image, as the module's doc says. containerd's unpacker takes
    /// a manifest's layers from the fetch, and fetches them itself once the
    /// config is in. Layers that no config of a known type names are fetched
    /// by no one.
    async fn transfer(&self, request: Request<TransferRequest>) -> Result<Response<()>, Status> {
        let called = self.0.enter(&request);
        let namespace_name = called.namespace()?;
        let request = request.into_inner();
        let source_end: OciRegistry = end(request.source, "containerd.types.transfer.OCIRegistry")?;
        let destination: ImageStore =
            end(request.destination, "containerd.types.transfer.ImageStore")?;
        if destination.manifest_limit > 0
            || destination.all_metadata
            || !destination.extra_references.is_empty()
            || request.options.is_some()
            || source_end.resolver.is_some()
        {
            return Err(unimplemented(
                "with no manifest limit, other metadata, extra reference, progress stream or \
                 resolver",
            ));
        }
        if !matches!(destination.platforms.as_slice(), [platform] if requested_amd64(platform)) {
            return Err(unimplemented("for linux/amd64 alone"));
        }
        let unpacks_supported = !destination.unpacks.is_empty()
            && destination.unpacks.iter().all(|unpack| {
                unpack.platform.as_ref().is_some_and(requested_amd64)
                    && matches!(unpack.snapshotter.as_str(), "" | SNAPSHOTTER)
            });
        if !unpacks_supported {
            return Err(unimplemented(
                "with unpacks for linux/amd64 into overlayfs alone",
            ));
        }

        let mut state = self.0.lock();
        let remote = state
            .remotes
            .get(&source_end.reference)
            .cloned()
            .ok_or_else(|| {
                Status::not_found(format!(
                    "failed to resolve image: {}: not found",
                    source_end.reference
                ))
            })?;
        let top = remote
            .blobs
            .first()
            .cloned()
            .ok_or_else(|| Status::not_found("the image has no manifest"))?;
        if Form::of(&remote.media_type).is_none() {
            return Err(unimplemented("no image but a manifest or an index"));
        }
        let top_digest = Digest::of(&top);
        let mut pull = Pull {
            state: &mut state,
            called: &called,
            namespace: namespace_name,
            registry: &remote.blobs,
        };

        // Each image's config, its bytes, and its layers, for the unpack once
        // every manifest is fetched.
        let mut images: Vec<(Blob, Bytes, Vec<Blob>)> = Vec::new();
        let top_size = u64::try_from(top.len()).unwrap_or(u64::MAX);
        let mut queue = vec![(top_digest.clone(), top_size, remote.media_type.clone())];
        while let Some((digest, document_size, media_type)) = queue.pop() {
            let bytes = pull.fetch(&digest, document_size, &media_type)?;
            let document = read(&bytes, &media_type)
                .map_err(|_| unimplemented("no document Pamir's reader refuses"))?;
            pull.label(
                &digest,
                collector_labels(&document.blobs).into_iter().collect(),
            );
            let mut children: Vec<Blob> = Vec::new();
            for child in document.blobs {
                if kept(child.platform.as_ref())? {
                    children.push(child);
                }
            }
            let (layers, others): (Vec<Blob>, Vec<Blob>) = children
                .into_iter()
                .partition(|child| is_layer_type(&child.media_type));
            let config = others
                .iter()
                .find(|child| is_config_type(&child.media_type))
                .cloned();
            for child in others.into_iter().rev() {
                if Form::of(&child.media_type).is_some() {
                    queue.push((child.digest, child.size, child.media_type));
                } else {
                    let fetched = pull.fetch(&child.digest, child.size, &child.media_type)?;
                    if let Some(config) = config
                        .as_ref()
                        .filter(|config| config.digest == child.digest)
                        && !layers.is_empty()
                    {
                        if images
                            .iter()
                            .any(|(other, _, _)| other.digest == config.digest)
                        {
                            return Err(unimplemented("no images that share a config"));
                        }
                        images.push((config.clone(), fetched, layers.clone()));
                    }
                }
            }
        }
        for (config, config_bytes, layers) in &images {
            pull.unpack(config, config_bytes, layers)?;
        }

        if destination.name.is_empty() {
            return Err(Status::not_found("the pull names no image"));
        }
        let now = state.now();
        let namespace = state.namespace_mut(namespace_name);
        namespace.exists = true;
        let created_at = namespace
            .images
            .get(&destination.name)
            .and_then(|image| image.created_at)
            .unwrap_or(now);
        let image = Image {
            name: destination.name.clone(),
            labels: stored(&destination.labels.into_iter().collect()),
            target: Some(Descriptor {
                media_type: remote.media_type,
                digest: top_digest.to_string(),
                size: size(top.len()),
                ..Descriptor::default()
            }),
            created_at: Some(created_at),
            updated_at: Some(now),
        };
        namespace.images.insert(destination.name.clone(), image);
        Ok(Response::new(()))
    }
}
