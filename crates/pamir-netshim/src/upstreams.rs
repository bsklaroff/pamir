//! Upstreams: sockets outside the pod, each reached through a file netshim
//! keeps in `/run/pod`. A connection to the file opens a connection to the
//! relay with `OpenUpstream`.
//!
//! | Shape | In `/run/pod` | There |
//! |---|---|---|
//! | a file at start | `<upstream>.sock` | from netshim's start to its end |
//! | a file | `<upstream>.sock` | while the relay names at least one pod for it |
//! | a directory | `<upstream>/`, and `<upstream>/<pod>.sock` for each pod | the directory always, a file while the relay names its pod |
//!
//! A file is removed by its name, and its socket closed. Connections already
//! carried through it are not ended by that. A file that should be there and
//! could not be bound is tried again, after 100 ms at first and at most 10 s
//! apart, until it is there.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    rc::Rc,
};

use pamir_identifiers::{PodName, SocketName};
use pamir_wire_protocol::{
    definitions::{Upstream, UpstreamShape},
    frame::NetshimOpen,
};
use tokio::{
    net::UnixListener,
    task::{self, AbortHandle, Id, coop::consume_budget, spawn_local},
    time::sleep,
};

use crate::{
    Backoff, ServeError, Shared, StartError, after_failed_accept, files, say::Fault,
    short_of_resources,
};

/// Each upstream of the definitions, sorted by name, and the files it has.
#[derive(Debug, Default)]
pub(crate) struct Upstreams {
    entries: Vec<Entry>,
}

/// Files no longer named, taken out of [`Upstreams`] to be removed a few at a
/// time.
#[derive(Debug, Default)]
pub(crate) struct Unnamed {
    files: Vec<ServedFile>,
}

impl Unnamed {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Removes each file. A list may drop thousands of pods, and each
    /// removal is several calls, so each first spends one unit of tokio's
    /// budget.
    pub(crate) async fn remove(self) {
        for file in self.files {
            consume_budget().await;
            drop(file);
        }
    }
}

/// One upstream and its files.
#[derive(Debug)]
struct Entry {
    upstream: Upstream,
    served: Served,
}

/// The files an upstream has.
#[derive(Debug)]
enum Served {
    /// One file, there for netshim's life. A socket that fails for good
    /// leaves it absent until a try again binds it.
    AtStart { file: Option<ServedFile> },
    /// One file for every pod named. A failed bind leaves it absent until a
    /// try again binds it.
    File {
        pods: BTreeSet<PodName>,
        file: Option<ServedFile>,
    },
    /// A file for each pod named. A failed bind leaves one absent until a try
    /// again binds it.
    Directory {
        pods: BTreeMap<PodName, Option<ServedFile>>,
    },
}

/// A file where netshim listens, named `name` in `/run/pod`, or in its
/// directory `within`. Dropped, it is removed, where it is still the file
/// bound, and its socket closed.
#[derive(Debug)]
struct ServedFile {
    files: Rc<Path>,
    within: Option<String>,
    name: String,
    identity: files::Identity,
    task: AbortHandle,
}

impl Drop for ServedFile {
    fn drop(&mut self) {
        self.task.abort();
        let _already_gone = files::remove_staged(
            &self.files,
            self.within.as_deref(),
            &self.name,
            self.identity,
        );
    }
}

/// Removes what an earlier netshim left of its own in `/run/pod`, makes the
/// staging directory and each upstream's directory, and binds each file at
/// start. A path listener's file belongs to its program, and is left.
pub(crate) fn start(shared: &Rc<Shared>) -> Result<(), StartError> {
    let run = files::open_directory(&shared.files).map_err(StartError::Files)?;
    files::make_directory(&run, files::STAGING, 0o700, None).map_err(StartError::Files)?;
    let mut entries = Vec::new();
    for upstream in shared.definitions.upstreams() {
        let failed = |error| StartError::Upstream {
            upstream: upstream.name.clone(),
            error,
        };
        let file = files::socket_file(upstream.name.as_str());
        let entry = match upstream.shape {
            UpstreamShape::FileAtStart => {
                files::remove_at(&run, &file).map_err(failed)?;
                let served = serve(shared, upstream, None).map_err(failed)?;
                Entry {
                    upstream: upstream.clone(),
                    served: Served::AtStart { file: Some(served) },
                }
            }
            UpstreamShape::File => {
                files::remove_at(&run, &file).map_err(failed)?;
                Entry {
                    upstream: upstream.clone(),
                    served: Served::File {
                        pods: BTreeSet::new(),
                        file: None,
                    },
                }
            }
            UpstreamShape::Directory => {
                files::make_directory(
                    &run,
                    upstream.name.as_str(),
                    files::directory_mode(upstream.mode.bits()),
                    Some((upstream.owner, upstream.group)),
                )
                .map_err(failed)?;
                Entry {
                    upstream: upstream.clone(),
                    served: Served::Directory {
                        pods: BTreeMap::new(),
                    },
                }
            }
        };
        entries.push(entry);
    }
    entries.sort_by(|one, other| one.upstream.name.cmp(&other.upstream.name));
    shared.upstreams.borrow_mut().entries = entries;
    Ok(())
}

impl Upstreams {
    /// The entry of `upstream`, where the definitions hold it.
    fn entry(&mut self, upstream: &SocketName) -> Option<&mut Entry> {
        let place = self
            .entries
            .binary_search_by(|entry| entry.upstream.name.cmp(upstream))
            .ok()?;
        self.entries.get_mut(place)
    }

    /// Whether the relay names the pods behind `upstream`: whether the
    /// definitions hold it, and its files are not there from the start.
    pub(crate) fn names_pods(&mut self, upstream: &SocketName) -> bool {
        self.entry(upstream)
            .is_some_and(|entry| match entry.served {
                Served::AtStart { .. } => false,
                Served::File { .. } | Served::Directory { .. } => true,
            })
    }

    /// The upstream leads to `pod`: binds its file where it has none. A
    /// message for an upstream the definitions lack, or for a file at start,
    /// is dropped, and so is a pod already named. A file is tried at once
    /// only when it first becomes wanted: an upstream's one file with its
    /// first pod, or a pod's file in a directory. A file that cannot be bound
    /// is left to [`bind_again`], so a list sent while binds fail makes one
    /// try for each file.
    pub(crate) fn add(&mut self, shared: &Rc<Shared>, upstream: &SocketName, pod: &PodName) {
        let Some(Entry { upstream, served }) = self.entry(upstream) else {
            return;
        };
        let failed = match served {
            Served::AtStart { .. } => false,
            Served::File { pods, file } => {
                let first = pods.is_empty();
                pods.insert(pod.clone()) && first && try_bind(shared, upstream, None, file).is_err()
            }
            Served::Directory { pods } => {
                !pods.contains_key(pod)
                    && try_bind(
                        shared,
                        upstream,
                        Some(pod),
                        pods.entry(pod.clone()).or_default(),
                    )
                    .is_err()
            }
        };
        if failed {
            shared.missing.notify_one();
        }
    }

    /// The upstream no longer leads to `pod`: removes its file, or an
    /// upstream's one file once no pod is named for it.
    pub(crate) fn remove(&mut self, upstream: &SocketName, pod: &PodName) {
        let Some(entry) = self.entry(upstream) else {
            return;
        };
        match &mut entry.served {
            Served::AtStart { .. } => {}
            Served::File { pods, file } => {
                pods.remove(pod);
                if pods.is_empty() {
                    *file = None;
                }
            }
            Served::Directory { pods } => {
                pods.remove(pod);
            }
        }
    }

    /// A whole list for `upstream` ended: takes out the file of each pod it
    /// did not name, for the caller to remove. A pod named again keeps its
    /// file.
    pub(crate) fn keep_only(
        &mut self,
        upstream: &SocketName,
        named: &BTreeSet<PodName>,
    ) -> Unnamed {
        let mut unnamed = Unnamed::default();
        let Some(entry) = self.entry(upstream) else {
            return unnamed;
        };
        match &mut entry.served {
            Served::AtStart { .. } => {}
            Served::File { pods, file } => {
                pods.retain(|pod| named.contains(pod));
                if pods.is_empty() {
                    unnamed.files.extend(file.take());
                }
            }
            Served::Directory { pods } => unnamed.files.extend(
                pods.extract_if(.., |pod, _| !named.contains(pod))
                    .filter_map(|(_, file)| file),
            ),
        }
        unnamed
    }

    /// Forgets the file of `upstream`, or of its `pod` where it is a
    /// directory, whose socket failed for good in the task `task`. The file is
    /// removed, and netshim tries to bind it again. A record whose file has
    /// another task is left: a list's end took out the file that failed, and
    /// the pod was named again since.
    fn forget(&mut self, upstream: &SocketName, pod: Option<&PodName>, task: Id) {
        let Some(entry) = self.entry(upstream) else {
            return;
        };
        let file = match (&mut entry.served, pod) {
            (Served::AtStart { file } | Served::File { file, .. }, None) => file,
            (Served::Directory { pods }, Some(pod)) => match pods.get_mut(pod) {
                Some(file) => file,
                None => return,
            },
            (Served::AtStart { .. } | Served::File { .. }, Some(_))
            | (Served::Directory { .. }, None) => return,
        };
        if file.as_ref().is_some_and(|served| served.task.id() == task) {
            *file = None;
        }
    }

    /// Whether any file that should be there is not, found without copying
    /// a name.
    fn any_missing(&self) -> bool {
        self.entries.iter().any(|entry| match &entry.served {
            Served::AtStart { file } => file.is_none(),
            Served::File { pods, file } => file.is_none() && !pods.is_empty(),
            Served::Directory { pods } => pods.values().any(Option::is_none),
        })
    }

    /// Each file that should be there and is not: the place of its upstream,
    /// and its pod where the upstream is a directory.
    fn missing(&self) -> Vec<(usize, Option<PodName>)> {
        let mut missing = Vec::new();
        for (place, entry) in self.entries.iter().enumerate() {
            match &entry.served {
                Served::AtStart { file } => {
                    if file.is_none() {
                        missing.push((place, None));
                    }
                }
                Served::File { pods, file } => {
                    if file.is_none() && !pods.is_empty() {
                        missing.push((place, None));
                    }
                }
                Served::Directory { pods } => missing.extend(
                    pods.iter()
                        .filter(|(_, file)| file.is_none())
                        .map(|(pod, _)| (place, Some(pod.clone()))),
                ),
            }
        }
        missing
    }

    /// Whether netshim can still bind files in the directory of the upstream
    /// at `place`: whether it is there, and still has the upstream's owner. A
    /// failure is said.
    fn check_directory(&self, shared: &Shared, place: usize) -> bool {
        let Some(Entry { upstream, .. }) = self.entries.get(place) else {
            return false;
        };
        let checked = files::check_upstream_directory(
            &shared.files,
            upstream.name.as_str(),
            (upstream.owner, upstream.group),
        );
        if let Err(error) = &checked {
            shared.faults.first(
                Fault::File,
                format_args!(
                    "netshim could not bind the files of {}/ in /run/pod: {error}",
                    upstream.name
                ),
            );
        }
        checked.is_ok()
    }

    /// Binds one file that [`Upstreams::missing`] listed, where it should
    /// still be there and still is not. Succeeds where it is there now, or no
    /// longer should be.
    fn bind_missing(
        &mut self,
        shared: &Rc<Shared>,
        place: usize,
        pod: Option<&PodName>,
    ) -> io::Result<()> {
        let Some(Entry { upstream, served }) = self.entries.get_mut(place) else {
            return Ok(());
        };
        match (served, pod) {
            (Served::AtStart { file }, None) => try_bind(shared, upstream, None, file),
            (Served::File { pods, file }, None) => {
                if pods.is_empty() {
                    Ok(())
                } else {
                    try_bind(shared, upstream, None, file)
                }
            }
            (Served::Directory { pods }, Some(pod)) => match pods.get_mut(pod) {
                Some(file) => try_bind(shared, upstream, Some(pod), file),
                None => Ok(()),
            },
            (Served::AtStart { .. } | Served::File { .. }, Some(_))
            | (Served::Directory { .. }, None) => Ok(()),
        }
    }
}

/// Tries again to bind the upstreams' files that could not be bound, after
/// 100 ms at first and at most 10 s apart, until every one is there. It waits
/// with no timer while none is missing. It never returns.
pub(crate) async fn bind_again(shared: &Rc<Shared>) -> ServeError {
    // A pass where every bind succeeds starts the waits again. So a socket
    // that binds and then fails for good at once is bound again every 100 ms.
    // netshim takes such a failure of a listening socket to be rare.
    let mut backoff = Backoff::default();
    loop {
        shared.missing.notified().await;
        loop {
            sleep(backoff.failed()).await;
            if bind_every_missing(shared).await {
                backoff.succeeded();
                break;
            }
        }
    }
}

/// Binds every file that should be there and is not, one at a time. Returns
/// whether every bind succeeded.
///
/// A pass looks once at each thing many files need, and not once for each
/// file. The staging directory is checked first, and the pass ends where it
/// fails. Each upstream's directory is checked before its files. Where the
/// check fails, the files are left for the next pass. So a directory gone with
/// thousands of files missing costs one look a pass. A shortage of
/// descriptors or memory fails every bind, and ends the pass. A file that
/// fails alone, such as one whose name holds something else, is still tried
/// each pass, and holds no other file back.
///
/// A directory may have thousands of files missing, and each bind is about
/// twenty calls, so each look and each bind first spends one unit of tokio's
/// budget.
async fn bind_every_missing(shared: &Rc<Shared>) -> bool {
    // A file the relay no longer names leaves nothing to bind, and the
    // waits end, whatever state the staging directory is in.
    if !shared.upstreams.borrow().any_missing() {
        return true;
    }
    if let Err(error) = files::check_staging(&shared.files) {
        shared.faults.first(
            Fault::File,
            format_args!("netshim could not bind in /run/pod: {error}"),
        );
        return false;
    }
    let missing = shared.upstreams.borrow().missing();
    let mut all = true;
    // The place of the upstream whose directory was looked at last, and
    // whether its files can be bound.
    let mut looked: Option<(usize, bool)> = None;
    for (place, pod) in missing {
        if pod.is_some() {
            let usable = match looked {
                Some((looked_place, usable)) if looked_place == place => usable,
                Some(_) | None => {
                    consume_budget().await;
                    let usable = shared.upstreams.borrow().check_directory(shared, place);
                    looked = Some((place, usable));
                    usable
                }
            };
            if !usable {
                all = false;
                continue;
            }
        }
        consume_budget().await;
        let bound = shared
            .upstreams
            .borrow_mut()
            .bind_missing(shared, place, pod.as_ref());
        if let Err(error) = bound {
            all = false;
            if short_of_resources(&error) {
                return false;
            }
        }
    }
    all
}

/// Binds the file of `upstream` where `file` holds none, and says a failure.
/// The file is the upstream's own, or the file of `pod` in the upstream's
/// directory.
fn try_bind(
    shared: &Rc<Shared>,
    upstream: &Upstream,
    pod: Option<&PodName>,
    file: &mut Option<ServedFile>,
) -> io::Result<()> {
    if file.is_none() {
        match serve(shared, upstream, pod) {
            Ok(served) => *file = Some(served),
            Err(error) => {
                shared.faults.first(
                    Fault::File,
                    format_args!(
                        "netshim could not bind {} in /run/pod: {error}",
                        shown(&upstream.name, pod)
                    ),
                );
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Binds the file of `upstream`, and serves it. The file is the upstream's own
/// in `/run/pod`, or the file of `pod` in the upstream's directory, and leads
/// to that pod.
fn serve(
    shared: &Rc<Shared>,
    upstream: &Upstream,
    pod: Option<&PodName>,
) -> io::Result<ServedFile> {
    let (within, name) = match pod {
        Some(pod) => (
            Some(upstream.name.as_str().to_owned()),
            files::socket_file(pod.as_str()),
        ),
        None => (None, files::socket_file(upstream.name.as_str())),
    };
    let (listener, identity) = files::bind_staged(
        &shared.files,
        within.as_deref(),
        &name,
        upstream.mode.bits(),
        (upstream.owner, upstream.group),
    )?;
    let task = spawn_local(accept(
        Rc::clone(shared),
        listener,
        upstream.name.clone(),
        pod.cloned(),
    ));
    Ok(ServedFile {
        files: Rc::clone(&shared.files),
        within,
        name,
        identity,
        task: task.abort_handle(),
    })
}

/// The file of `upstream`, or of its `pod` in its directory, as netshim's
/// lines show it.
fn shown(upstream: &SocketName, pod: Option<&PodName>) -> String {
    match pod {
        Some(pod) => format!("{upstream}/{}", files::socket_file(pod.as_str())),
        None => files::socket_file(upstream.as_str()),
    }
}

/// Takes each connection to the file of `upstream`, or of its `pod` in its
/// directory, and opens a connection to the relay for it. A socket that fails
/// for good has its file forgotten. The record that holds the file removes
/// it, since a file is there only while its socket is. netshim then tries to
/// bind the file again.
async fn accept(
    shared: Rc<Shared>,
    listener: UnixListener,
    upstream: SocketName,
    pod: Option<PodName>,
) {
    let mut backoff = Backoff::default();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                backoff.succeeded();
                let shared = Rc::clone(&shared);
                let frame = NetshimOpen::Upstream {
                    upstream: upstream.clone(),
                    pod: pod.clone(),
                };
                spawn_local(async move { shared.open_to_relay(stream, frame).await });
            }
            Err(error) => {
                if let Err(error) = after_failed_accept(error, &mut backoff).await {
                    shared.faults.first(
                        Fault::Upstream,
                        format_args!(
                            "netshim stopped serving {}: {error}",
                            shown(&upstream, pod.as_ref())
                        ),
                    );
                    // The record's file stops this task as it is dropped.
                    shared
                        .upstreams
                        .borrow_mut()
                        .forget(&upstream, pod.as_ref(), task::id());
                    shared.missing.notify_one();
                    return;
                }
            }
        }
    }
}
