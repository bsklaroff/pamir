//! A registry inside the test's process, the source of a real containerd's
//! pulls.
//!
//! The registry serves the part of the OCI distribution API a pull reads:
//! a manifest by tag or by digest, and a blob by digest. It listens on the
//! loopback address over plain HTTP. containerd tries HTTPS first for a
//! loopback registry, and falls back to HTTP (containerd's source,
//! `core/remotes/docker/config/hosts.go`). It falls back when the answer to
//! its TLS greeting begins `HTTP/`, as hyper's `400` does
//! (`core/remotes/docker/resolver.go`, `isTLSError`).

use std::{
    collections::BTreeMap,
    convert::Infallible,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
};

use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use pamir_image_store::record::{Algorithm, Digest};
use prost::bytes::Bytes;
use serde_json::{Value, from_slice};
use tokio::{net::TcpListener, spawn, task::JoinHandle};

/// A manifest the registry serves, with the media type it is served as.
struct Manifest {
    media_type: String,
    bytes: Bytes,
}

/// The registry's contents: manifests by repository and by tag or digest,
/// and blobs by repository and digest. A repository holds the blobs pushed
/// to it alone, as a real registry's repository does.
#[derive(Default)]
struct Held {
    manifests: BTreeMap<(String, String), Arc<Manifest>>,
    blobs: BTreeMap<(String, String), Bytes>,
}

/// A registry the test fills, serving on a loopback port.
pub(crate) struct Registry {
    address: SocketAddr,
    held: Arc<Mutex<Held>>,
    task: JoinHandle<()>,
}

impl Registry {
    /// Starts a registry on a free loopback port.
    pub(crate) async fn start() -> io::Result<Registry> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let held = Arc::new(Mutex::new(Held::default()));
        let serving = Arc::clone(&held);
        let task = spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let held = Arc::clone(&serving);
                spawn(async move {
                    let service = service_fn(move |request| {
                        let response = answer(&held, &request);
                        async move { Ok::<_, Infallible>(response) }
                    });
                    // A connection the puller closes ends here, with nothing
                    // to report.
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok(Registry {
            address,
            held,
            task,
        })
    }

    /// Serves an image under a repository and a tag: its manifest's media
    /// type, and its blobs with the manifest first. Each blob is served by
    /// its SHA-256 digest and by its SHA-512 one. A blob that is itself a
    /// manifest, as an index's entries are, is served as one by its digests
    /// too.
    /// Returns the reference that names the image to a pull.
    pub(crate) fn serve(
        &self,
        repository: &str,
        tag: &str,
        media_type: &str,
        blobs: Vec<Bytes>,
    ) -> String {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        for (place, blob) in blobs.into_iter().enumerate() {
            // An index's manifests are fetched as manifests, by digest, with
            // the media type each names. A child whose `mediaType` names no
            // manifest is served as a blob alone. Every test's images allow
            // that.
            let media_type = if place == 0 {
                Some(media_type.to_owned())
            } else {
                from_slice::<Value>(&blob).ok().and_then(|document| {
                    document["mediaType"]
                        .as_str()
                        .filter(|media_type| media_type.contains("manifest"))
                        .map(str::to_owned)
                })
            };
            let manifest = media_type.map(|media_type| {
                Arc::new(Manifest {
                    media_type,
                    bytes: blob.clone(),
                })
            });
            if place == 0
                && let Some(manifest) = &manifest
            {
                held.manifests.insert(
                    (repository.to_owned(), tag.to_owned()),
                    Arc::clone(manifest),
                );
            }
            for algorithm in [Algorithm::Sha256, Algorithm::Sha512] {
                let digest = algorithm.digest(&blob).to_string();
                if let Some(manifest) = &manifest {
                    held.manifests.insert(
                        (repository.to_owned(), digest.clone()),
                        Arc::clone(manifest),
                    );
                }
                held.blobs
                    .insert((repository.to_owned(), digest), blob.clone());
            }
        }
        format!("{}/{repository}:{tag}", self.address)
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Answers one request of the distribution API.
fn answer(held: &Mutex<Held>, request: &Request<Incoming>) -> Response<Full<Bytes>> {
    let held = held.lock().unwrap_or_else(PoisonError::into_inner);
    let path = request.uri().path();
    // A blob is answered with the digest it was asked for by, and a
    // manifest asked for by its tag with its SHA-256 digest.
    let found = path.strip_prefix("/v2/").and_then(|rest| {
        if let Some((repository, reference)) = rest.rsplit_once("/manifests/") {
            let manifest = held
                .manifests
                .get(&(repository.to_owned(), reference.to_owned()))?;
            let digest = reference
                .parse::<Digest>()
                .unwrap_or_else(|_| Digest::of(&manifest.bytes));
            Some((manifest.media_type.clone(), manifest.bytes.clone(), digest))
        } else if let Some((repository, digest)) = rest.rsplit_once("/blobs/") {
            let blob = held
                .blobs
                .get(&(repository.to_owned(), digest.to_owned()))?;
            let digest = digest.parse::<Digest>().ok()?;
            Some(("application/octet-stream".to_owned(), blob.clone(), digest))
        } else {
            None
        }
    });
    let mut response = Response::builder();
    let body = match (path, found) {
        ("/v2/", _) => Bytes::new(),
        (_, Some((media_type, bytes, digest))) => {
            response = response
                .header(header::CONTENT_TYPE, media_type)
                .header("Docker-Content-Digest", digest.to_string())
                .header(header::CONTENT_LENGTH, bytes.len());
            if request.method() == Method::HEAD {
                Bytes::new()
            } else {
                bytes
            }
        }
        (_, None) => {
            response = response.status(StatusCode::NOT_FOUND);
            Bytes::new()
        }
    };
    response
        .body(Full::new(body))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}
