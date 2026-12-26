use std::{collections::BTreeMap, fmt::Write};

use insta::{assert_snapshot, with_settings};
use pamir_containerd::{
    api::containerd::{
        services::{
            content::v1::{Info, InfoRequest, UpdateRequest},
            diff::v1::ApplyRequest,
            images::v1::{CreateImageRequest, DeleteImageRequest, Image},
            leases::v1::{CreateRequest, DeleteRequest, ListRequest},
            snapshots::v1::{CommitSnapshotRequest, PrepareSnapshotRequest, StatSnapshotRequest},
        },
        types::Descriptor,
    },
    client::Namespaced,
    content::{ReadError, Writer, read_whole},
    failure::failure,
    transfer::pull,
};
use pamir_containerd_fake::{archive, gzip, zstd};
use pamir_image_store::{
    lease::{Lease, LeaseId, LeaseKind, filter},
    manifest::{Blob, Part, chain_keys, collector_labels, diff_ids, read, snapshot_label},
    record::{Algorithm, Digest},
};
use prost::bytes::Bytes;
use prost_types::FieldMask;
use tonic::{Code, Status};

use crate::{
    Outcome, Rig, SNAPSHOTTER, held, image_config, image_manifest, namespace, snapshot, uploading,
};

/// Writes a blob with the labels its writer gives it.
async fn push(
    calls: &Namespaced,
    blob: &[u8],
    labels: BTreeMap<String, String>,
) -> Result<Digest, Status> {
    let digest = Digest::of(blob);
    let mut writer = Writer::open(calls, digest.as_str()).await?;
    writer.write(Bytes::copy_from_slice(blob)).await?;
    writer.commit(&digest, labels).await?;
    Ok(digest)
}

/// An image pushed and then unpacked, as the registry and the pod runner do the
/// two between them, and the records containerd's collector then keeps.
///
/// The registry writes the blobs under an upload lease, and the manifest with
/// the labels that name its blobs. It makes the record, and gives the lease
/// up. The pod runner unpacks under a lease made for the unpack: each layer
/// prepared, applied, and committed under its chain's key, and the config
/// labeled with the top one. With the lease deleted, the record keeps
/// everything through those labels. A second unpack of the same image finds a
/// layer committed already, and its lease then holds that layer too. It is cut
/// short with a layer half made, and deleting its lease gives that layer to the
/// collector. Removing the record gives the collector the rest.
#[tokio::test]
async fn an_image_is_unpacked_under_a_lease_of_its_own() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    // The registry's half: the blobs, the manifest with its labels, the record.
    // The first layer is compressed with gzip and the second with Zstandard.
    let first = archive(&[("one", b"layer one")])?;
    let second = archive(&[("two", b"layer two")])?;
    let config = format!(
        r#"{{"rootfs":{{"type":"layers","diff_ids":["{}","{}"]}}}}"#,
        Digest::of(&first),
        Digest::of(&second),
    );
    let first_layer = gzip(&first)?;
    let second_layer = zstd(&second);
    let upload = uploading(&calls, "app").await?;
    let pushing = calls.leased(&upload);
    let first_digest = push(&pushing, &first_layer, BTreeMap::new()).await?;
    let second_digest = push(&pushing, &second_layer, BTreeMap::new()).await?;
    let config_digest = push(&pushing, config.as_bytes(), BTreeMap::new()).await?;
    let manifest = format!(
        r#"{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{first_digest}","size":{}}},{{"mediaType":"application/vnd.oci.image.layer.v1.tar+zstd","digest":"{second_digest}","size":{}}}]}}"#,
        config.len(),
        first_layer.len(),
        second_layer.len(),
    );
    let media_type = "application/vnd.oci.image.manifest.v1+json";
    let named = read(manifest.as_bytes(), media_type)?;
    let manifest_digest = push(
        &pushing,
        manifest.as_bytes(),
        collector_labels(&named.blobs),
    )
    .await?;
    calls
        .images()
        .create(CreateImageRequest {
            image: Some(Image {
                name: "app:1".to_owned(),
                target: Some(Descriptor {
                    media_type: media_type.to_owned(),
                    digest: manifest_digest.to_string(),
                    size: i64::try_from(manifest.len())?,
                    ..Descriptor::default()
                }),
                ..Image::default()
            }),
            ..CreateImageRequest::default()
        })
        .await?;
    // The record names the manifest now, and the registry gives the upload
    // up.
    calls
        .leases()
        .delete(DeleteRequest {
            id: upload.to_string(),
            sync: false,
        })
        .await?;

    // The pod runner's half: the unpack.
    let lease: LeaseId = "pamir-unpack-1".parse()?;
    calls
        .leases()
        .create(CreateRequest {
            id: lease.to_string(),
            labels: Lease::Unpack.labels().into_iter().collect(),
        })
        .await?;
    let leased = calls.leased(&lease);
    let config_read = read_whole(&calls, &config_digest, 1 << 20).await?;
    let diff_ids = diff_ids(&config_read)?;
    let keys = chain_keys(&diff_ids);
    let layers: Vec<&Blob> = named
        .blobs
        .iter()
        .filter(|blob| match blob.part {
            Part::Layer(_) => true,
            Part::Config | Part::Manifest(_) => false,
        })
        .collect();
    let mut parent = String::new();
    for (place, ((layer, diff_id), key)) in layers.iter().zip(&diff_ids).zip(&keys).enumerate() {
        let working = format!("unpack-1-{key}");
        let prepared = leased
            .snapshots()
            .prepare(PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                key: working.clone(),
                parent: parent.clone(),
                ..PrepareSnapshotRequest::default()
            })
            .await?
            .into_inner();
        let applied = leased
            .without_deadline()
            .diff()
            .apply(ApplyRequest {
                diff: Some(Descriptor {
                    media_type: layer.media_type.clone(),
                    digest: layer.digest.to_string(),
                    size: i64::try_from(layer.size)?,
                    ..Descriptor::default()
                }),
                mounts: prepared.mounts,
                ..ApplyRequest::default()
            })
            .await?
            .into_inner()
            .applied
            .unwrap_or_default();
        // The pod runner checks the bytes containerd wrote out against the
        // config, and not the layer's own digest.
        let answered = if applied.digest == diff_id.as_str() {
            "its diff id".to_owned()
        } else if applied.digest == layer.digest.as_str() {
            "its own digest".to_owned()
        } else {
            applied.digest
        };
        writeln!(
            outcomes,
            "layer {place} applied, and answered with {answered}"
        )?;
        leased
            .snapshots()
            .commit(CommitSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_owned(),
                name: key.to_string(),
                key: working,
                ..CommitSnapshotRequest::default()
            })
            .await?;
        parent = key.to_string();
    }
    // containerd reads a layer by its media type. A layer compressed with
    // gzip, named as an uncompressed archive, is not an archive.
    let misnamed_mounts = leased
        .snapshots()
        .prepare(PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: "unpack-1-misnamed".to_owned(),
            ..PrepareSnapshotRequest::default()
        })
        .await?
        .into_inner()
        .mounts;
    let misnamed = leased
        .without_deadline()
        .diff()
        .apply(ApplyRequest {
            diff: Some(Descriptor {
                media_type: "application/vnd.oci.image.layer.v1.tar".to_owned(),
                digest: first_digest.to_string(),
                size: i64::try_from(first_layer.len())?,
                ..Descriptor::default()
            }),
            mounts: misnamed_mounts,
            ..ApplyRequest::default()
        })
        .await;
    writeln!(
        outcomes,
        "a layer compressed with gzip, applied as uncompressed: {:?}",
        misnamed
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;
    let label = snapshot_label(SNAPSHOTTER);
    calls
        .content()
        .update(UpdateRequest {
            info: Some(Info {
                digest: config_digest.to_string(),
                labels: [(label.clone(), parent.clone())].into(),
                ..Info::default()
            }),
            update_mask: Some(FieldMask {
                paths: vec![format!("labels.{label}")],
            }),
        })
        .await?;
    calls
        .leases()
        .delete(DeleteRequest {
            id: lease.to_string(),
            sync: false,
        })
        .await?;

    // A second unpack of the image. Its first layer is committed already.
    let second: LeaseId = "pamir-unpack-2".parse()?;
    calls
        .leases()
        .create(CreateRequest {
            id: second.to_string(),
            labels: Lease::Unpack.labels().into_iter().collect(),
        })
        .await?;
    let leased = calls.leased(&second);
    let first_key = keys.first().ok_or("no layers")?;
    leased
        .snapshots()
        .prepare(PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: "unpack-2-first".to_owned(),
            ..PrepareSnapshotRequest::default()
        })
        .await?;
    let met = leased
        .snapshots()
        .commit(CommitSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            name: first_key.to_string(),
            key: "unpack-2-first".to_owned(),
            ..CommitSnapshotRequest::default()
        })
        .await;
    writeln!(
        outcomes,
        "a layer committed a second time: {:?}",
        met.map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;
    for (resource_type, id) in held(&calls, &second).await? {
        let named = if id == first_key.as_str() {
            "the committed layer"
        } else if id == "unpack-2-first" {
            "the layer half made"
        } else {
            "another"
        };
        writeln!(
            outcomes,
            "the second unpack's lease holds {resource_type} {named}"
        )?;
    }
    rig.collect(&web).await?;
    writeln!(
        outcomes,
        "a layer half made, under its lease: {}",
        snapshot(&calls, "unpack-2-first").await?
    )?;

    // pamird finds the leases of unpacks at its start, and deletes each.
    let found = calls
        .leases()
        .list(ListRequest {
            filters: vec![filter(LeaseKind::Unpack)],
        })
        .await?
        .into_inner()
        .leases;
    for lease in found {
        writeln!(outcomes, "an unpack's lease found: {}", lease.id)?;
        calls
            .leases()
            .delete(DeleteRequest {
                id: lease.id,
                sync: false,
            })
            .await?;
    }
    rig.collect(&web).await?;
    writeln!(
        outcomes,
        "a layer half made, its lease deleted: {}",
        snapshot(&calls, "unpack-2-first").await?
    )?;
    for (place, key) in keys.iter().enumerate() {
        writeln!(
            outcomes,
            "layer {place}, with the record there: {}",
            snapshot(&calls, key.as_str()).await?
        )?;
    }

    calls
        .images()
        .delete(DeleteImageRequest {
            name: "app:1".to_owned(),
            ..DeleteImageRequest::default()
        })
        .await?;
    rig.collect(&web).await?;
    for (place, key) in keys.iter().enumerate() {
        writeln!(
            outcomes,
            "layer {place}, with the record removed: {}",
            snapshot(&calls, key.as_str()).await?
        )?;
    }
    let config_left = match read_whole(&calls, &config_digest, 1 << 20).await {
        Ok(_) => "there",
        Err(ReadError::Call(status)) if status.code() == Code::NotFound => "gone",
        Err(error) => return Err(error.into()),
    };
    writeln!(
        outcomes,
        "the config, with the record removed: {config_left}"
    )?;

    // containerd names the directory it mounted the snapshot on.
    with_settings!({filters => vec![(r"mount callback failed on \S+:", "mount callback failed on [mount]:")]}, {
        assert_snapshot!(outcomes, @r#"
        layer 0 applied, and answered with its diff id
        layer 1 applied, and answered with its diff id
        a layer compressed with gzip, applied as uncompressed: Some((Unknown, "mount callback failed on [mount]: unexpected EOF"))
        a layer committed a second time: Some((AlreadyExists, "snapshot \"sha256:3cd9b910f820e600c0209bb6fa83dd8f7890a3094ee3bda71c4cf7a268ecc898\": already exists"))
        the second unpack's lease holds snapshots/overlayfs the committed layer
        the second unpack's lease holds snapshots/overlayfs the layer half made
        a layer half made, under its lease: there
        an unpack's lease found: pamir-unpack-2
        a layer half made, its lease deleted: gone
        layer 0, with the record there: there
        layer 1, with the record there: there
        layer 0, with the record removed: gone
        layer 1, with the record removed: gone
        the config, with the record removed: gone
        "#);
    });
    Ok(())
}

/// An index is pulled for `linux/amd64` alone. containerd fetches that
/// platform's manifest and its blobs, unpacks the layer, and fetches nothing
/// for the other platforms, an amd64 of another variant among them. It labels
/// the index for every manifest it names, numbered by their places, before it
/// leaves any out.
#[tokio::test]
async fn an_index_is_pulled_for_its_platform() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    let files = archive(&[("hello", b"hello, index")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = image_manifest(&config, &layer, Algorithm::Sha256);
    // The other platform's manifest names a blob the registry does not
    // hold, so a pull that fetched it would fail.
    let other = Bytes::from(format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":1}},"layers":[]}}"#,
        Digest::of(b"a config the registry does not hold")
    ));
    let variant = Bytes::from(format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":1}},"layers":[]}}"#,
        Digest::of(b"another config the registry does not hold")
    ));
    let index = Bytes::from(format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{},"platform":{{"os":"linux","architecture":"arm64"}}}},{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{},"platform":{{"os":"linux","architecture":"amd64"}}}},{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{}","size":{},"platform":{{"os":"linux","architecture":"amd64","variant":"v3"}}}}]}}"#,
        Digest::of(&other),
        other.len(),
        Digest::of(&manifest),
        manifest.len(),
        Digest::of(&variant),
        variant.len(),
    ));
    let key = diff_ids(&config)?.first().ok_or("no layers")?.to_string();
    let reference = rig
        .serve(
            "index",
            "1",
            "application/vnd.oci.image.index.v1+json",
            vec![
                index.clone(),
                manifest.clone(),
                config,
                layer,
                other.clone(),
                variant.clone(),
            ],
        )
        .await?;
    calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/index:1", SNAPSHOTTER))
        .await?;

    writeln!(outcomes, "the layer: {}", snapshot(&calls, &key).await?)?;
    let index_labels = calls
        .content()
        .info(InfoRequest {
            digest: Digest::of(&index).to_string(),
        })
        .await?
        .into_inner()
        .info
        .unwrap_or_default()
        .labels;
    for (label, digest) in index_labels.into_iter().collect::<BTreeMap<_, _>>() {
        if label.starts_with("containerd.io/gc.ref.") {
            let named = if digest == Digest::of(&manifest).as_str() {
                "amd64"
            } else if digest == Digest::of(&other).as_str() {
                "arm64"
            } else if digest == Digest::of(&variant).as_str() {
                "amd64/v3"
            } else {
                "another"
            };
            writeln!(outcomes, "the index's label {label}: the {named} manifest")?;
        }
    }
    for (name, blob) in [
        ("amd64", &manifest),
        ("arm64", &other),
        ("amd64/v3", &variant),
    ] {
        let info = calls
            .content()
            .info(InfoRequest {
                digest: Digest::of(blob).to_string(),
            })
            .await;
        writeln!(
            outcomes,
            "the {name} manifest: {:?}",
            info.map(|_| "fetched")
                .map_err(|status| (status.code(), status.message().to_owned()))
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    the layer: there
    the index's label containerd.io/gc.ref.content.m.0: the arm64 manifest
    the index's label containerd.io/gc.ref.content.m.1: the amd64 manifest
    the index's label containerd.io/gc.ref.content.m.2: the amd64/v3 manifest
    the amd64 manifest: Ok("fetched")
    the arm64 manifest: Err((NotFound, "content digest sha256:bfb5c5b352eb12c8032e97e0cfbf85aa7e94b3d69b7e712eead41ea37902c0b4: not found"))
    the amd64/v3 manifest: Err((NotFound, "content digest sha256:7afb0fe440ab8e381f3b1680cee529c9326679450065269c3cc4c91975fc04f5: not found"))
    "#);
    Ok(())
}

/// An image whose manifest names its config and its layer by SHA-512 is
/// pulled and unpacked, and the pull labels the blobs it fetched by those
/// digests. containerd checks a layer against its diff id with SHA-256
/// alone, so an image whose config names a SHA-512 diff id is not unpacked,
/// and its pull fails.
#[tokio::test]
async fn an_image_named_by_sha512_is_pulled() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    let files = archive(&[("hello", b"hello, SHA-512")])?;
    let layer = Bytes::from(gzip(&files)?);
    let image = |diff_id: &Digest| {
        let config = image_config(diff_id.as_str());
        let manifest = image_manifest(&config, &layer, Algorithm::Sha512);
        (manifest, config)
    };
    let labels = |digest: Digest| {
        let mut content = calls.content();
        async move {
            let info = content
                .info(InfoRequest {
                    digest: digest.to_string(),
                })
                .await?
                .into_inner()
                .info
                .unwrap_or_default();
            Ok::<_, Status>(info.labels)
        }
    };

    let diff_id = Digest::of(&files);
    let (manifest, config) = image(&diff_id);
    let reference = rig
        .serve(
            "sha512",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config.clone(), layer.clone()],
        )
        .await?;
    calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/sha512:1", SNAPSHOTTER))
        .await?;
    let key = diff_id.to_string();
    writeln!(outcomes, "the layer: {}", snapshot(&calls, &key).await?)?;
    let config_labels = labels(Algorithm::Sha512.digest(&config)).await?;
    writeln!(
        outcomes,
        "the config's snapshot label: {:?}",
        config_labels.get(&snapshot_label(SNAPSHOTTER))
    )?;
    let layer_labels = labels(Algorithm::Sha512.digest(&layer)).await?;
    writeln!(
        outcomes,
        "the layer's uncompressed label: {:?}",
        layer_labels.get("containerd.io/uncompressed")
    )?;
    writeln!(outcomes, "the layer's diff id: {key}")?;

    let (manifest, config) = image(&Algorithm::Sha512.digest(&files));
    let reference = rig
        .serve(
            "sha512",
            "2",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/sha512:2", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "an image whose diff id is SHA-512: {:?}",
        refused.map_err(|status| (status.code(), failure(&status), status.message().to_owned()))
    )?;
    assert_snapshot!(outcomes, @r#"
    the layer: there
    the config's snapshot label: Some("sha256:b29e90f04d5f3c492721589847ddb1a2cc54e265cb063adfee0d217e1919e632")
    the layer's uncompressed label: Some("sha256:b29e90f04d5f3c492721589847ddb1a2cc54e265cb063adfee0d217e1919e632")
    the layer's diff id: sha256:b29e90f04d5f3c492721589847ddb1a2cc54e265cb063adfee0d217e1919e632
    an image whose diff id is SHA-512: Err((Unknown, Unknown, "wrong diff id \"sha256:b29e90f04d5f3c492721589847ddb1a2cc54e265cb063adfee0d217e1919e632\" calculated on extraction \"sha512:442ddffa7d2a213e81667ca63a67bad747adce9bd6f893987a3cbedacc6ba531045fc5f923d158c845224421478028bdf1669a91bdd9b25e241796808ac74ca0\", desc \"sha512:1815d06f8284ed67c79c8918baa6f4d7625eeeaed24c2af78f52f3195f1e6bd60dc22e79ae76434eaca80ea1e150c2331180b64f0cad595d8eee24837f474bf9\""))
    "#);
    Ok(())
}

/// A pull under a lease puts on it each blob it fetched and each snapshot
/// it made. A layer whose snapshot is already there is neither fetched nor
/// checked. The second pull's lease therefore holds the layer's snapshot
/// and not the layer's blob, though the store holds the blob. That pull is
/// from a repository that lacks the layer. A lease that is not there fails
/// the pull, in words that depend on whether the namespace holds the image.
/// So does a tag the registry lacks.
#[tokio::test]
async fn a_pull_holds_what_it_fetched_and_skips_what_is_there() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    let files = archive(&[("hello", b"hello, lease")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = image_manifest(&config, &layer, Algorithm::Sha256);
    let reference = rig
        .serve(
            "leased",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest.clone(), config.clone(), layer.clone()],
        )
        .await?;
    calls
        .leases()
        .create(CreateRequest {
            id: "pamir-test-pull".to_owned(),
            labels: [].into(),
        })
        .await?;
    let leased: LeaseId = "pamir-test-pull".parse()?;
    calls
        .leased(&leased)
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/leased:1", SNAPSHOTTER))
        .await?;
    let names = [
        (Digest::of(&manifest).to_string(), "the manifest"),
        (Digest::of(&config).to_string(), "the config"),
        (Digest::of(&layer).to_string(), "the layer"),
        (Digest::of(&files).to_string(), "the layer's snapshot"),
    ];
    for (resource_type, id) in held(&calls, &leased).await? {
        let named = names
            .iter()
            .find(|(digest, _)| *digest == id)
            .map_or("another", |(_, name)| *name);
        writeln!(outcomes, "the pull's lease holds {resource_type} {named}")?;
    }

    let unpacked = calls
        .snapshots()
        .stat(StatSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: Digest::of(&files).to_string(),
        })
        .await?
        .into_inner()
        .info
        .unwrap_or_default();
    let mut label_names: Vec<String> = unpacked.labels.into_keys().collect();
    label_names.sort();
    writeln!(outcomes, "the layer's snapshot is labeled {label_names:?}")?;

    let reference = rig
        .serve(
            "leased-again",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config],
        )
        .await?;
    calls
        .leases()
        .create(CreateRequest {
            id: "pamir-test-pull-again".to_owned(),
            labels: [].into(),
        })
        .await?;
    let again: LeaseId = "pamir-test-pull-again".parse()?;
    let pulled = calls
        .leased(&again)
        .without_deadline()
        .transfer()
        .transfer(pull(
            &reference,
            "registry.example/leased-again:1",
            SNAPSHOTTER,
        ))
        .await;
    writeln!(
        outcomes,
        "pulled again from a repository with no layer: {:?}",
        pulled.map(|_| "pulled").map_err(|status| status.code())
    )?;
    for (resource_type, id) in held(&calls, &again).await? {
        let named = names
            .iter()
            .find(|(digest, _)| *digest == id)
            .map_or("another", |(_, name)| *name);
        writeln!(
            outcomes,
            "the second pull's lease holds {resource_type} {named}"
        )?;
    }

    let missing: LeaseId = "pamir-test-not-there".parse()?;
    let refused = calls
        .leased(&missing)
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/leased:3", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a pull under a lease that is not there: {:?}",
        refused
            .map(|_| "pulled")
            .map_err(|status| (status.code(), status.message().to_owned()))
    )?;

    // containerd refuses the lease in other words where the namespace holds
    // none of the image.
    let unheld_files = archive(&[("hello", b"hello, unheld")])?;
    let unheld_layer = Bytes::from(gzip(&unheld_files)?);
    let unheld_config = image_config(Digest::of(&unheld_files).as_str());
    let unheld_manifest = image_manifest(&unheld_config, &unheld_layer, Algorithm::Sha256);
    let unheld = rig
        .serve(
            "unheld",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![unheld_manifest, unheld_config, unheld_layer],
        )
        .await?;
    let refused = calls
        .leased(&missing)
        .without_deadline()
        .transfer()
        .transfer(pull(&unheld, "registry.example/unheld:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a pull of an image the namespace lacks, under a lease that is not there: {:?}",
        refused
            .map(|_| "pulled")
            .map_err(|status| (status.code(), status.message().to_owned()))
    )?;

    let (repository, _) = unheld.rsplit_once(':').ok_or("no tag")?;
    let absent = format!("{repository}:absent");
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&absent, "registry.example/unheld:absent", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a pull of a tag the registry lacks: {:?}",
        refused
            .map(|_| "pulled")
            .map_err(|status| (status.code(), status.message().to_owned()))
    )?;

    // The registry is another host against the fake and against containerd.
    with_settings!({filters => vec![(r"(registry\.example|127\.0\.0\.1:\d+)/", "[registry]/")]}, {
        assert_snapshot!(outcomes, @r#"
        the pull's lease holds content the manifest
        the pull's lease holds content the config
        the pull's lease holds content the layer
        the pull's lease holds snapshots/overlayfs the layer's snapshot
        the layer's snapshot is labeled ["containerd.io/snapshot.ref", "containerd.io/snapshot/diff-id"]
        pulled again from a repository with no layer: Ok("pulled")
        the second pull's lease holds content the manifest
        the second pull's lease holds content the config
        the second pull's lease holds snapshots/overlayfs the layer's snapshot
        a pull under a lease that is not there: Err((NotFound, "unable to lease content: lease does not exist: not found"))
        a pull of an image the namespace lacks, under a lease that is not there: Err((NotFound, "lease does not exist: not found"))
        a pull of a tag the registry lacks: Err((NotFound, "failed to resolve image: [registry]/unheld:absent: not found"))
        "#);
    });
    Ok(())
}

/// An image's manifest naming its config and one gzipped layer by SHA-256,
/// with the size it names for the layer.
fn manifest_naming(config: &[u8], layer: &[u8], layer_size: usize) -> Bytes {
    Bytes::from(format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"{}","size":{layer_size}}}]}}"#,
        Digest::of(config),
        config.len(),
        Digest::of(layer),
    ))
}

/// containerd refuses to pull an image its registry serves broken: one whose
/// layer the registry lacks, or holds longer or shorter than the manifest
/// says, one whose manifest names a layer of size 0, and one whose config
/// names more diff ids than the manifest names layers. The namespace holds
/// none of the images, so containerd fetches each.
#[tokio::test]
async fn a_broken_image_is_refused() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    let files = archive(&[("hello", b"hello, missing")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = image_manifest(&config, &layer, Algorithm::Sha256);
    let reference = rig
        .serve(
            "missing",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/missing:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a layer the registry lacks: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let files = archive(&[("hello", b"hello, long")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = manifest_naming(&config, &layer, layer.len() - 1);
    let reference = rig
        .serve(
            "long",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/long:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a layer longer than its manifest says: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let files = archive(&[("hello", b"hello, short")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = manifest_naming(&config, &layer, layer.len() + 1);
    let reference = rig
        .serve(
            "short",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/short:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a layer shorter than its manifest says: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let files = archive(&[("hello", b"hello, empty")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = manifest_naming(&config, &layer, 0);
    let reference = rig
        .serve(
            "empty",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/empty:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a layer whose manifest says it has no bytes: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let files = archive(&[("hello", b"hello, counted")])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = Bytes::from(format!(
        r#"{{"architecture":"amd64","os":"linux","rootfs":{{"type":"layers","diff_ids":["{}","{}"]}}}}"#,
        Digest::of(&files),
        Digest::of(b"another layer"),
    ));
    let manifest = image_manifest(&config, &layer, Algorithm::Sha256);
    let reference = rig
        .serve(
            "counted",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    let refused = calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/counted:1", SNAPSHOTTER))
        .await;
    writeln!(
        outcomes,
        "a config with more diff ids than the manifest has layers: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    // The registry is another host against the fake and against containerd.
    with_settings!({filters => vec![(r"(registry\.example|127\.0\.0\.1:\d+)/", "[registry]/")]}, {
        assert_snapshot!(outcomes, @r#"
        a layer the registry lacks: Some((NotFound, "failed to copy: httpReadSeeker: failed open: could not fetch content descriptor sha256:83ad2b2a1dc8f5260f795bb6c2bebfa70f6d6ed007d8b764f10f9b29ceda02e9 (application/vnd.oci.image.layer.v1.tar+gzip) from remote: not found"))
        a layer longer than its manifest says: Some((FailedPrecondition, "failed commit on ref \"layer-sha256:c159a63ffe83be08fe41501d823d8b0c9e44683b1d7d283dea1130e1c642b9eb\": \"layer-sha256:c159a63ffe83be08fe41501d823d8b0c9e44683b1d7d283dea1130e1c642b9eb\" failed size validation: 92 != 91: failed precondition"))
        a layer shorter than its manifest says: Some((Unknown, "short read: expected 93 bytes but got 92: unexpected EOF"))
        a layer whose manifest says it has no bytes: Some((InvalidArgument, "unable to fetch descriptor (sha256:09c6878012d9a331577d46cfe480ecbdce9af33c012d7854bc29a711688fb89d) which reports content size of zero: invalid argument"))
        a config with more diff ids than the manifest has layers: Some((Unknown, "number of layers and diffIDs don't match: 1 != 2"))
        "#);
    });
    Ok(())
}
