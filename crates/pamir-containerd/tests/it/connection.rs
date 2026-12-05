use std::{collections::BTreeMap, fmt::Write};

use insta::assert_snapshot;
use pamir_containerd::{
    api::containerd::{
        services::{
            containers::v1::{Container, CreateContainerRequest, container::Runtime},
            content::v1::{Info, UpdateRequest},
            images::v1::{CreateImageRequest, Image, ListImagesRequest},
            leases::v1::{CreateRequest, ListRequest},
            namespaces::v1::{CreateNamespaceRequest, GetNamespaceRequest, Namespace},
            snapshots::v1::PrepareSnapshotRequest,
        },
        types::Descriptor,
    },
    content::Writer,
    namespaces::found,
};
use pamir_image_store::{
    lease::{EXPIRE_LABEL, Expiry, Lease, start_lease_id},
    namespace::take_up,
    record::Digest,
};
use prost::bytes::Bytes;
use prost_types::{Any, FieldMask};

use crate::{Outcome, Rig, SNAPSHOTTER, held, namespace, uploading};

/// A namespace's containerd namespace is taken up from containerd's listing.
///
/// containerd answers a question about one namespace with success and no
/// labels whether or not the namespace exists, so only the listing shows one
/// that is absent. A namespace that some record was written to exists with
/// no label, and Pamir did not make it.
#[tokio::test]
async fn a_namespace_is_taken_up_from_the_listing() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let other = namespace("other")?;
    let mut namespaces = rig.containerd.namespaces();
    let mut outcomes = String::new();

    let absent = found(&rig.containerd, &web).await?;
    writeln!(
        outcomes,
        "absent: {absent:?}, so {:?}",
        take_up(web.namespace(), absent.as_ref())
    )?;
    let asked = namespaces
        .get(GetNamespaceRequest {
            name: web.to_string(),
        })
        .await?
        .into_inner()
        .namespace
        .unwrap_or_default();
    writeln!(
        outcomes,
        "absent, asked for by name: {} {:?}",
        asked.name, asked.labels
    )?;

    namespaces
        .create(CreateNamespaceRequest {
            namespace: Some(Namespace {
                name: web.to_string(),
                labels: web.labels().into_iter().collect(),
            }),
        })
        .await?;
    let made = found(&rig.containerd, &web).await?;
    writeln!(
        outcomes,
        "made: {made:?}, so {:?}",
        take_up(web.namespace(), made.as_ref())
    )?;
    writeln!(
        outcomes,
        "made, for another namespace: {:?}",
        take_up(other.namespace(), made.as_ref())
    )?;

    // A lease written to a namespace nobody made brings the namespace into
    // being, with no label.
    rig.containerd
        .namespace(&other)
        .leases()
        .create(CreateRequest {
            id: "another-program".to_owned(),
            labels: [].into(),
        })
        .await?;
    let written = found(&rig.containerd, &other).await?;
    writeln!(
        outcomes,
        "written to and never made: {written:?}, so {:?}",
        take_up(other.namespace(), written.as_ref())
    )?;

    let again = namespaces
        .create(CreateNamespaceRequest {
            namespace: Some(Namespace {
                name: web.to_string(),
                ..Namespace::default()
            }),
        })
        .await;
    writeln!(
        outcomes,
        "made again: {:?}",
        again
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    // The name a namespace `a--b` would have. containerd takes no two
    // separators in a row, so a namespace's name has none.
    let doubled = namespaces
        .create(CreateNamespaceRequest {
            namespace: Some(Namespace {
                name: "pamir-a--b".to_owned(),
                ..Namespace::default()
            }),
        })
        .await;
    writeln!(
        outcomes,
        "pamir-a--b: {:?}",
        doubled
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    assert_snapshot!(outcomes, @r#"
    absent: None, so Make
    absent, asked for by name: pamir-web {}
    made: Some({"pamir.dev/namespace": "web"}), so Take
    made, for another namespace: Refuse(LabelledFor("web"))
    written to and never made: Some({}), so Refuse(Unlabelled)
    made again: Some((AlreadyExists, "namespace \"pamir-web\": already exists"))
    pamir-a--b: Some((InvalidArgument, "identifier \"pamir-a--b\" must match ^[A-Za-z0-9]+(?:[._-](?:[A-Za-z0-9]+))*$: invalid argument"))
    "#);
    Ok(())
}

/// A handle sets its namespace on every call made through it, and its lease
/// where it has one. A record made in one namespace is not in another, and
/// the lease holds a blob written under it.
#[tokio::test]
async fn a_call_names_its_namespace_and_its_lease() -> Outcome {
    let rig = Rig::start().await?;
    let web = rig.containerd.namespace(&namespace("web")?);
    let other = rig.containerd.namespace(&namespace("other")?);
    let mut outcomes = String::new();

    let blob = Bytes::from_static(b"a manifest");
    let digest = Digest::of(&blob);
    let lease = start_lease_id();
    web.leases()
        .create(CreateRequest {
            id: lease.to_string(),
            labels: Lease::Start.labels().into_iter().collect(),
        })
        .await?;
    let mut writer = Writer::open(&web.leased(&lease), "upload-1").await?;
    writeln!(
        outcomes,
        "leased while written: {:?}",
        held(&web, &lease).await?
    )?;
    writer.write(blob.clone()).await?;
    writer.commit(&digest, BTreeMap::new()).await?;
    writeln!(
        outcomes,
        "leased once committed: {:?}",
        held(&web, &lease).await?
    )?;

    web.images()
        .create(CreateImageRequest {
            image: Some(Image {
                name: "app:1".to_owned(),
                target: Some(Descriptor {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
                    digest: digest.to_string(),
                    size: 10,
                    ..Descriptor::default()
                }),
                ..Image::default()
            }),
            ..CreateImageRequest::default()
        })
        .await?;
    let images = web
        .images()
        .list(ListImagesRequest::default())
        .await?
        .into_inner()
        .images;
    let names: Vec<_> = images.into_iter().map(|image| image.name).collect();
    writeln!(outcomes, "images of web: {names:?}")?;
    let images = other
        .images()
        .list(ListImagesRequest::default())
        .await?
        .into_inner()
        .images;
    let names: Vec<_> = images.into_iter().map(|image| image.name).collect();
    writeln!(outcomes, "images of other: {names:?}")?;

    writeln!(outcomes, "calls:")?;
    for called in rig.proxy.calls() {
        writeln!(
            outcomes,
            "  {} in {:?} under {:?}",
            called.method, called.namespace, called.lease
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    leased while written: [("ingests", "upload-1")]
    leased once committed: [("content", "sha256:e59625a822497c164d60705eb3fd6975c375ca213b8140137a826a77790986a9")]
    images of web: ["app:1"]
    images of other: []
    calls:
      Leases/Create in Some("pamir-web") under None
      Content/Write in Some("pamir-web") under Some("pamir-start")
      Leases/ListResources in Some("pamir-web") under None
      Leases/ListResources in Some("pamir-web") under None
      Images/Create in Some("pamir-web") under None
      Images/List in Some("pamir-web") under None
      Images/List in Some("pamir-other") under None
    "#);
    Ok(())
}

/// containerd's collector removes a lease past the end its label gives, by
/// the wall clock, and keeps one whose end is ahead. It reads the end as Go
/// reads RFC 3339, so an end another tool wrote with a fraction and an
/// offset counts too.
///
/// No test writes under a lease that has ended: containerd may collect it
/// at any moment.
#[tokio::test]
async fn a_lease_past_its_end_is_collected() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    calls
        .leases()
        .create(CreateRequest {
            id: "pamir-test-ended".to_owned(),
            labels: Lease::Upload {
                repository: "app".parse()?,
                expires: Expiry::from_unix(1),
            }
            .labels()
            .into_iter()
            .collect(),
        })
        .await?;
    calls
        .leases()
        .create(CreateRequest {
            id: "another-tool-ended".to_owned(),
            labels: [(
                EXPIRE_LABEL.to_owned(),
                "2000-01-01T00:00:00.5+01:00".to_owned(),
            )]
            .into(),
        })
        .await?;
    calls
        .leases()
        .create(CreateRequest {
            id: "pamir-test-ongoing".to_owned(),
            labels: Lease::Upload {
                repository: "app".parse()?,
                expires: Expiry::from_unix(4_102_444_800),
            }
            .labels()
            .into_iter()
            .collect(),
        })
        .await?;

    rig.collect(&web).await?;
    let leases = calls
        .leases()
        .list(ListRequest::default())
        .await?
        .into_inner()
        .leases;
    let ids: Vec<String> = leases.into_iter().map(|lease| lease.id).collect();
    assert_snapshot!(format!("{ids:?}"), @r#"["pamir-test-ongoing"]"#);
    Ok(())
}

/// A listing's filters read as containerd reads them, in the forms Pamir
/// writes: a field or a label, by a bare or a quoted name, equal to a bare or
/// a quoted value. A list of filters is matched by an object that matches
/// any. A label's name with a `/` in it is refused unless it is quoted.
#[tokio::test]
async fn a_listing_is_filtered_as_containerd_filters_it() -> Outcome {
    let rig = Rig::start().await?;
    let calls = rig.containerd.namespace(&namespace("web")?);
    for (id, kind) in [("one", "a"), ("two", "b")] {
        calls
            .leases()
            .create(CreateRequest {
                id: id.to_owned(),
                labels: [("kind".to_owned(), kind.to_owned())].into(),
            })
            .await?;
    }
    // The ids of the leases a list of filters matches, or the refusal.
    let listed = |filters: &[&str]| {
        let mut leases = calls.leases();
        let filters: Vec<String> = filters.iter().map(|filter| (*filter).to_owned()).collect();
        async move {
            match leases.list(ListRequest { filters }).await {
                Ok(listed) => {
                    let ids: Vec<String> = listed
                        .into_inner()
                        .leases
                        .into_iter()
                        .map(|lease| lease.id)
                        .collect();
                    format!("{ids:?}")
                }
                Err(status) => format!("{:?} {}", status.code(), status.message()),
            }
        }
    };
    let mut outcomes = String::new();
    writeln!(outcomes, "id==one: {}", listed(&["id==one"]).await)?;
    writeln!(
        outcomes,
        "labels.kind==\"b\": {}",
        listed(&[r#"labels.kind=="b""#]).await
    )?;
    writeln!(
        outcomes,
        "labels.\"kind\"==b: {}",
        listed(&[r#"labels."kind"==b"#]).await
    )?;
    writeln!(
        outcomes,
        "id==one or id==two: {}",
        listed(&["id==one", "id==two"]).await
    )?;
    // containerd reads a label's name with a `/` only in quotes, as
    // `pamir-image-store`'s `filter` writes it.
    writeln!(
        outcomes,
        "labels.pamir.dev/lease==unpack: {}",
        listed(&["labels.pamir.dev/lease==unpack"]).await
    )?;
    assert_snapshot!(outcomes, @r#"
    id==one: ["one"]
    labels.kind=="b": ["two"]
    labels."kind"==b: ["two"]
    id==one or id==two: ["one", "two"]
    labels.pamir.dev/lease==unpack: InvalidArgument filters: parse error: [labels.pamir.dev >|/|< lease==unpack]: quoted literal not terminated: invalid argument: invalid argument
    "#);
    Ok(())
}

/// containerd refuses a label whose key and value together are longer than
/// 4096 bytes on the records Pamir labels, and takes one on a lease. The
/// refusal names the record's labels and the key's first 64 bytes.
#[tokio::test]
async fn a_label_too_long_is_refused() -> Outcome {
    let rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();
    let key = format!("pamir.dev/{}", "k".repeat(70));
    let labels: BTreeMap<String, String> = [(key, "v".repeat(4096))].into();

    let refused = rig
        .containerd
        .namespaces()
        .create(CreateNamespaceRequest {
            namespace: Some(Namespace {
                name: web.to_string(),
                labels: labels.clone().into_iter().collect(),
            }),
        })
        .await;
    writeln!(
        outcomes,
        "a namespace: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let refused = calls
        .leases()
        .create(CreateRequest {
            id: "pamir-test-labelled".to_owned(),
            labels: labels.clone().into_iter().collect(),
        })
        .await;
    writeln!(
        outcomes,
        "a lease: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let refused = calls
        .images()
        .create(CreateImageRequest {
            image: Some(Image {
                name: "app:1".to_owned(),
                labels: labels.clone().into_iter().collect(),
                target: Some(Descriptor {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
                    digest: Digest::of(b"app").to_string(),
                    size: 1,
                    ..Descriptor::default()
                }),
                ..Image::default()
            }),
            ..CreateImageRequest::default()
        })
        .await;
    writeln!(
        outcomes,
        "an image: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let refused = calls
        .containers()
        .create(CreateContainerRequest {
            container: Some(Container {
                id: "labelled".to_owned(),
                labels: labels.clone().into_iter().collect(),
                runtime: Some(Runtime {
                    name: "io.containerd.runc.v2".to_owned(),
                    options: None,
                }),
                spec: Some(Any {
                    type_url: "types.containerd.io/opencontainers/runtime-spec/1/Spec".to_owned(),
                    value: b"{}".to_vec(),
                }),
                ..Container::default()
            }),
        })
        .await;
    writeln!(
        outcomes,
        "a container: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let refused = calls
        .snapshots()
        .prepare(PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: "labelled".to_owned(),
            labels: labels.clone().into_iter().collect(),
            ..PrepareSnapshotRequest::default()
        })
        .await;
    writeln!(
        outcomes,
        "a snapshot: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    let mut writer = Writer::open(&calls, "upload-1").await?;
    writer.write(Bytes::from_static(b"a blob")).await?;
    let refused = writer.commit(&Digest::of(b"a blob"), labels.clone()).await;
    writeln!(
        outcomes,
        "a blob: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;
    // The blob is held under a lease, so that the collector keeps it.
    let held_calls = calls.leased(&uploading(&calls, "app").await?);
    let mut writer = Writer::open(&held_calls, "upload-2").await?;
    writer.write(Bytes::from_static(b"a blob")).await?;
    writer
        .commit(&Digest::of(b"a blob"), BTreeMap::new())
        .await?;
    let (key, value) = labels.into_iter().next().ok_or("no label")?;
    let refused = calls
        .content()
        .update(UpdateRequest {
            info: Some(Info {
                digest: Digest::of(b"a blob").to_string(),
                labels: [(key.clone(), value)].into(),
                ..Info::default()
            }),
            update_mask: Some(FieldMask {
                paths: vec![format!("labels.{key}")],
            }),
        })
        .await;
    writeln!(
        outcomes,
        "a blob's labels updated: {:?}",
        refused
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    assert_snapshot!(outcomes, @r#"
    a namespace: Some((InvalidArgument, "namespace.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    a lease: None
    an image: Some((InvalidArgument, "image.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    a container: Some((InvalidArgument, "create container failed validation: containers.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    a snapshot: Some((InvalidArgument, "info.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    a blob: Some((InvalidArgument, "info.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    a blob's labels updated: Some((InvalidArgument, "info.Labels: label key and value length (4176 bytes) greater than maximum size (4096 bytes), key: pamir.dev/kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk: invalid argument"))
    "#);
    Ok(())
}
