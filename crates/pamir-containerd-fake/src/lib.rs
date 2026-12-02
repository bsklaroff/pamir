//! A containerd for tests, served inside the test's own process on a unix
//! socket, from the services containerd's schema generates, over records it
//! keeps in memory. A test drives it through [`Fake`] for the things
//! containerd does without being called. The fake serves what Pamir's code
//! and the tests against both backends ask, and runs its garbage collector
//! before every call. `docs/reference/internals/containerd.md` gives the
//! three rules the fake follows.

mod collector;
mod filter;
mod layer;
mod services;
mod state;

use std::{
    fs, io,
    mem::take,
    net::Shutdown,
    os::unix::net::UnixStream as StdUnixStream,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use pamir_containerd::api::containerd::{
    events::TaskOom,
    services::{
        containers::v1::containers_server::ContainersServer,
        content::v1::content_server::ContentServer, diff::v1::diff_server::DiffServer,
        events::v1::events_server::EventsServer, images::v1::images_server::ImagesServer,
        introspection::v1::introspection_server::IntrospectionServer,
        leases::v1::leases_server::LeasesServer,
        namespaces::v1::namespaces_server::NamespacesServer,
        snapshots::v1::snapshots_server::SnapshotsServer, tasks::v1::tasks_server::TasksServer,
        transfer::v1::transfer_server::TransferServer, version::v1::version_server::VersionServer,
    },
};
use prost::bytes::Bytes;
use rustix::{
    io::Errno,
    net::{RecvFlags, recv},
};
use tokio::{
    net::{UnixListener, UnixStream},
    spawn,
    sync::mpsc,
    task::JoinHandle,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, transport::Server};

use crate::{
    services::{
        Service,
        tasks::{exit, task},
    },
    state::{Remote, Shared},
};

pub use crate::layer::{archive, gzip, zstd};

/// The longest message containerd takes, and so the fake takes
/// (containerd's source, `defaults/defaults.go`).
const LARGEST_MESSAGE: usize = 16 << 20;

/// The connections the fake holds open, each kept so that a restart can
/// close it.
type Connections = Arc<Mutex<Vec<StdUnixStream>>>;

/// A fake containerd, and a test's handle to drive it.
pub struct Fake {
    shared: Arc<Shared>,
    socket: PathBuf,
    connections: Connections,
    tasks: Vec<JoinHandle<()>>,
}

impl Fake {
    /// Starts a fake that listens on `containerd.sock` in `directory`. The
    /// directories of its content and its snapshots are named as containerd
    /// names them, under its root.
    pub fn start(directory: &Path) -> io::Result<Fake> {
        let content_root = directory.join("root/io.containerd.content.v1.content");
        let snapshots_root = directory.join("root/io.containerd.snapshotter.v1.overlayfs");
        fs::create_dir_all(&content_root)?;
        fs::create_dir_all(&snapshots_root)?;
        let mut fake = Fake {
            shared: Arc::new(Shared::new(content_root, snapshots_root)),
            socket: directory.join("containerd.sock"),
            connections: Connections::default(),
            tasks: Vec::new(),
        };
        fake.listen()?;
        Ok(fake)
    }

    /// The path of the fake's socket.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Ends the fake as a containerd that dies ends. Every connection
    /// closes, the socket goes, every subscription is dropped, and no
    /// writer holds an upload. The records and the uploads stay, as
    /// containerd's stay on disk, and so do the tasks, as a shim outlives
    /// containerd.
    pub async fn stop(&mut self) -> io::Result<()> {
        for task in self.tasks.drain(..) {
            task.abort();
            // The task holds the listener. The listener closes when the task
            // is gone.
            let _ = task.await;
        }
        close(&self.connections);
        self.shared.lock().end();
        fs::remove_file(&self.socket)
    }

    /// Starts a stopped fake again, on the same socket and with the records
    /// it had. containerd runs its collector soon after it starts, and the
    /// fake runs it before the first call, as before every call.
    pub fn resume(&mut self) -> io::Result<()> {
        self.listen()
    }

    /// Ends a task's process with a status, as a program that exits by
    /// itself does. The exit's event follows.
    pub fn exit(&self, namespace: &str, container: &str, status: u32) -> Result<(), Status> {
        exit(&mut self.shared.lock(), namespace, container, status)
    }

    /// Kills a task for want of memory. containerd says so in an event of
    /// its own, and the task's exit follows.
    pub fn kill_for_memory(&self, namespace: &str, container: &str) -> Result<(), Status> {
        let mut state = self.shared.lock();
        task(state.namespace_mut(namespace), namespace, container)?;
        state.publish_message(
            namespace,
            "/tasks/oom",
            "containerd.events.TaskOOM",
            &TaskOom {
                container_id: container.to_owned(),
            },
        );
        exit(&mut state, namespace, container, 137)
    }

    /// Gives the registry a pull fetches from an image: its manifest's media
    /// type, and its blobs with the manifest first.
    pub fn serve(&self, reference: &str, media_type: &str, blobs: Vec<Bytes>) {
        self.shared.lock().remotes.insert(
            reference.to_owned(),
            Remote {
                media_type: media_type.to_owned(),
                blobs,
            },
        );
    }

    fn listen(&mut self) -> io::Result<()> {
        let listener = UnixListener::bind(&self.socket)?;
        let (accepted, incoming) = mpsc::channel::<io::Result<UnixStream>>(16);
        let connections = Arc::clone(&self.connections);
        self.tasks.push(spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let stream = keep(stream, &connections);
                if accepted.send(stream).await.is_err() {
                    break;
                }
            }
        }));
        let service = Service(Arc::clone(&self.shared));
        let server = Server::builder()
            .add_service(
                NamespacesServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                ContentServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                ImagesServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                LeasesServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                EventsServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                ContainersServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                TasksServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                SnapshotsServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                DiffServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                TransferServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                VersionServer::new(service.clone()).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .add_service(
                IntrospectionServer::new(service).max_decoding_message_size(LARGEST_MESSAGE),
            )
            .serve_with_incoming(ReceiverStream::new(incoming));
        self.tasks.push(spawn(async move {
            // The server ends when the fake stops, with nothing to report.
            let _ = server.await;
        }));
        Ok(())
    }
}

impl Drop for Fake {
    /// Stops the fake's listener and server, and closes its connections,
    /// so that nothing of it outlives the test's handle.
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        close(&self.connections);
    }
}

/// Closes every connection the fake holds open.
fn close(connections: &Connections) {
    let held = take(&mut *connections.lock().unwrap_or_else(PoisonError::into_inner));
    for connection in held {
        // A connection that has already closed refuses this.
        let _ = connection.shutdown(Shutdown::Both);
    }
}

/// Keeps a second handle to a connection, so that a restart can close it
/// under the server serving it. A connection whose client closed it is let
/// go at the next one. One the server drops stays open until the fake
/// stops, and the fake's server drops none while it runs.
fn keep(stream: UnixStream, connections: &Connections) -> io::Result<UnixStream> {
    let stream = stream.into_std()?;
    let mut kept = connections.lock().unwrap_or_else(PoisonError::into_inner);
    // A peek that does not wait reads nothing from a closed connection,
    // and refuses on an open one with nothing to read.
    kept.retain(|connection| {
        recv(
            connection,
            &mut [0; 1],
            RecvFlags::PEEK | RecvFlags::DONTWAIT,
        )
        .map_or_else(|error| error == Errno::AGAIN, |(read, _)| read > 0)
    });
    kept.push(stream.try_clone()?);
    UnixStream::from_std(stream)
}
