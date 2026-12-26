use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_containerd::{
    api::containerd::{
        events::{TaskExit, TaskOom},
        services::{
            containers::v1::{
                Container, CreateContainerRequest, DeleteContainerRequest, ListContainersRequest,
                container::Runtime,
            },
            leases::v1::{CreateRequest, DeleteResourceRequest, Resource},
            snapshots::v1::PrepareSnapshotRequest,
            tasks::v1::{CreateTaskRequest, DeleteTaskRequest, ListTasksRequest, StartRequest},
        },
    },
    follow::{Followed, follow},
    transfer::pull,
};
use pamir_containerd_fake::{archive, gzip};
use pamir_image_store::{
    lease::{Lease, snapshot_resource, start_lease_id},
    manifest::{chain_keys, diff_ids},
    namespace::ContainerdNamespace,
    record::{Algorithm, Digest},
};
use prost::{Message, bytes::Bytes};
use prost_types::Any;
use serde_json::json;
use tokio::sync::mpsc::Receiver;

use crate::{
    Outcome, Rig, SNAPSHOTTER, held, image_config, image_manifest, live, namespace, rig::PROGRAM,
    snapshot,
};

/// An image of one layer that holds a program at `/bin/busybox`, as the
/// blobs a registry serves: the manifest, the config, and the layer.
fn image(program: &[u8]) -> Result<[Bytes; 3], Box<dyn Error>> {
    let files = archive(&[("bin/busybox", program)])?;
    let layer = Bytes::from(gzip(&files)?);
    let config = image_config(Digest::of(&files).as_str());
    let manifest = image_manifest(&config, &layer, Algorithm::Sha256);
    Ok([manifest, config, layer])
}

/// A container's record as containerd takes one: with a runtime, a spec, and
/// a snapshotter beside its snapshot's key.
///
/// The spec runs [`PROGRAM`] in namespaces of its own, under a memory limit
/// of 32 MiB with no swap.
fn container(namespace: &ContainerdNamespace, id: &str) -> Container {
    let spec = json!({
        "ociVersion": "1.2.0",
        "process": {
            "user": {"uid": 0, "gid": 0},
            "args": PROGRAM,
            "env": ["PATH=/bin"],
            "cwd": "/",
        },
        "root": {"path": "rootfs"},
        "hostname": id,
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc"},
            {
                "destination": "/dev",
                "type": "tmpfs",
                "source": "tmpfs",
                "options": ["nosuid", "strictatime", "mode=755", "size=65536k"],
            },
        ],
        "linux": {
            "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}],
            "resources": {"memory": {"limit": 33_554_432, "swap": 33_554_432}},
            "cgroupsPath": format!("/{namespace}/{id}"),
        },
    });
    Container {
        id: id.to_owned(),
        runtime: Some(Runtime {
            name: "io.containerd.runc.v2".to_owned(),
            options: None,
        }),
        spec: Some(Any {
            type_url: "types.containerd.io/opencontainers/runtime-spec/1/Spec".to_owned(),
            value: spec.to_string().into_bytes(),
        }),
        snapshotter: SNAPSHOTTER.to_owned(),
        snapshot_key: id.to_owned(),
        ..Container::default()
    }
}

/// Says in lines what the follower told its reader of a task's end: a kill
/// for want of memory, where `killed` says one comes, and the task's exit.
/// containerd's shim sends the two from tasks of their own, in either order,
/// and may say more than once that the kernel killed the process. The lines
/// say each once, the kill first.
async fn told(followed: &mut Receiver<Followed>, killed: bool) -> Result<String, Box<dyn Error>> {
    let mut oom = None;
    let mut exit = None;
    while exit.is_none() || (killed && oom.is_none()) {
        let event = match followed.recv().await {
            Some(Followed::Event(event)) => event,
            Some(Followed::Live) => continue,
            Some(Followed::Lost(reason)) => return Err(format!("lost: {reason}").into()),
            None => return Err("the follower ended".into()),
        };
        let body = event.event.unwrap_or_default();
        match event.topic.as_str() {
            "/tasks/oom" => oom = Some(TaskOom::decode(body.value.as_slice())?.container_id),
            "/tasks/exit" => exit = Some(TaskExit::decode(body.value.as_slice())?),
            topic => return Err(format!("an event of {topic}").into()),
        }
    }
    let mut lines = String::new();
    if let Some(container) = oom {
        writeln!(lines, "event: {container} killed for want of memory")?;
    }
    let exit = exit.ok_or("no exit")?;
    write!(
        lines,
        "event: {} exited {}",
        exit.container_id, exit.exit_status
    )?;
    Ok(lines)
}

/// A container's start and its end, as the pod runner makes them.
///
/// The layer prepared for a container is kept by the namespace's start lease
/// until the container that names it exists, and afterwards by the container.
/// The collector may take a layer prepared under no lease, and the
/// container's layer once the container is gone. A task's exit arrives as an
/// event, and so does a kill for want of memory, before or after the exit.
/// A task is deleted before its container.
///
/// Against a real containerd the test pulls over HTTP and runs a program,
/// twice, and takes a few seconds.
#[tokio::test]
async fn a_container_is_started_under_the_start_lease() -> Outcome {
    let mut rig = Rig::start().await?;
    let web = namespace("web")?;
    let calls = rig.containerd.namespace(&web);
    let mut outcomes = String::new();

    let [manifest, config, layer] = image(&rig.program()?)?;
    let parent = chain_keys(&diff_ids(&config)?)
        .pop()
        .ok_or("no layers")?
        .to_string();
    let reference = rig
        .serve(
            "app",
            "1",
            "application/vnd.oci.image.manifest.v1+json",
            vec![manifest, config, layer],
        )
        .await?;
    calls
        .without_deadline()
        .transfer()
        .transfer(pull(&reference, "registry.example/app:1", SNAPSHOTTER))
        .await?;
    writeln!(
        outcomes,
        "the image's top layer: {}",
        snapshot(&calls, &parent).await?
    )?;

    let lease = start_lease_id();
    calls
        .leases()
        .create(CreateRequest {
            id: lease.to_string(),
            labels: Lease::Start.labels().into_iter().collect(),
        })
        .await?;
    let rootfs = calls
        .leased(&lease)
        .snapshots()
        .prepare(PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: "leased".to_owned(),
            parent: parent.clone(),
            ..PrepareSnapshotRequest::default()
        })
        .await?
        .into_inner()
        .mounts;
    calls
        .snapshots()
        .prepare(PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.to_owned(),
            key: "unleased".to_owned(),
            parent: parent.clone(),
            ..PrepareSnapshotRequest::default()
        })
        .await?;
    rig.collect(&web).await?;
    writeln!(
        outcomes,
        "a layer under the start lease, collected: {}",
        snapshot(&calls, "leased").await?
    )?;
    writeln!(
        outcomes,
        "a layer under no lease, collected: {}",
        snapshot(&calls, "unleased").await?
    )?;

    calls
        .containers()
        .create(CreateContainerRequest {
            container: Some(container(&web, "leased")),
        })
        .await?;
    calls
        .leases()
        .delete_resource(DeleteResourceRequest {
            id: lease.to_string(),
            resource: Some(Resource {
                id: "leased".to_owned(),
                r#type: snapshot_resource(SNAPSHOTTER),
            }),
        })
        .await?;
    let held = held(&calls, &lease).await?;
    rig.collect(&web).await?;
    writeln!(
        outcomes,
        "the lease holds {} things, and the layer is {}",
        held.len(),
        snapshot(&calls, "leased").await?
    )?;
    let mut listed = calls
        .containers()
        .list_stream(ListContainersRequest {
            filters: vec!["id==leased".to_owned()],
        })
        .await?
        .into_inner();
    while let Some(message) = listed.message().await? {
        let container = message.container.unwrap_or_default();
        writeln!(
            outcomes,
            "container listed: {} on {}",
            container.id, container.snapshot_key
        )?;
    }

    let mut followed = follow(
        &rig.containerd,
        &web,
        vec![
            "topic==\"/tasks/exit\"".to_owned(),
            "topic==\"/tasks/oom\"".to_owned(),
        ],
    );
    live(&mut followed).await?;
    let mut tasks = calls.tasks();
    let recordless = tasks
        .create(CreateTaskRequest {
            container_id: "unleased".to_owned(),
            ..CreateTaskRequest::default()
        })
        .await;
    writeln!(
        outcomes,
        "a task for a container with no record: {:?}",
        recordless
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;
    tasks
        .create(CreateTaskRequest {
            container_id: "leased".to_owned(),
            rootfs: rootfs.clone(),
            ..CreateTaskRequest::default()
        })
        .await?;
    tasks
        .start(StartRequest {
            container_id: "leased".to_owned(),
            ..StartRequest::default()
        })
        .await?;
    let running = tasks
        .delete(DeleteTaskRequest {
            container_id: "leased".to_owned(),
        })
        .await;
    writeln!(
        outcomes,
        "a running task deleted: {:?}",
        running
            .map_err(|status| (status.code(), status.message().to_owned()))
            .err()
    )?;

    // The program ends by itself, and its container is started again on the
    // same layer.
    rig.exit(&web, "leased").await?;
    writeln!(outcomes, "{}", told(&mut followed, false).await?)?;
    tasks
        .delete(DeleteTaskRequest {
            container_id: "leased".to_owned(),
        })
        .await?;
    tasks
        .create(CreateTaskRequest {
            container_id: "leased".to_owned(),
            rootfs: rootfs.clone(),
            ..CreateTaskRequest::default()
        })
        .await?;
    tasks
        .start(StartRequest {
            container_id: "leased".to_owned(),
            ..StartRequest::default()
        })
        .await?;

    rig.kill_for_memory(&web, "leased").await?;
    writeln!(outcomes, "{}", told(&mut followed, true).await?)?;
    let listed = tasks
        .list(ListTasksRequest::default())
        .await?
        .into_inner()
        .tasks;
    for task in listed {
        writeln!(
            outcomes,
            "task listed: {} with status {}, exited {}",
            task.id, task.status, task.exit_status
        )?;
    }

    tasks
        .delete(DeleteTaskRequest {
            container_id: "leased".to_owned(),
        })
        .await?;
    calls
        .containers()
        .delete(DeleteContainerRequest {
            id: "leased".to_owned(),
        })
        .await?;
    // Nothing holds the container's layer now, and the collector takes it.
    rig.collect(&web).await?;
    writeln!(
        outcomes,
        "the container's layer, with its container gone: {}",
        snapshot(&calls, "leased").await?
    )?;
    writeln!(
        outcomes,
        "the image's top layer, with its container gone: {}",
        snapshot(&calls, &parent).await?
    )?;

    assert_snapshot!(outcomes, @r#"
    the image's top layer: there
    a layer under the start lease, collected: there
    a layer under no lease, collected: gone
    the lease holds 0 things, and the layer is there
    container listed: leased on leased
    a task for a container with no record: Some((NotFound, "container \"unleased\" in namespace \"pamir-web\": not found"))
    a running task deleted: Some((Unknown, "failed to delete task: cannot delete a running process"))
    event: leased exited 3
    event: leased killed for want of memory
    event: leased exited 137
    task listed: leased with status 3, exited 137
    the container's layer, with its container gone: gone
    the image's top layer, with its container gone: there
    "#);
    Ok(())
}
