//! The records the fake keeps in memory, and the step every call takes
//! before its own work. That step reads the call's namespace and lease, and
//! runs the garbage collector.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use pamir_containerd::api::containerd::{
    services::{containers::v1::Container, images::v1::Image},
    types::Envelope,
    v1::types::Status as ProcessStatus,
};
use prost::{Message, bytes::Bytes};
use prost_types::{Any, Timestamp};
use sha2::Sha256;
use tokio::sync::mpsc::UnboundedSender;
use tonic::{Request, Response, Status};

use crate::{collector::collect, filter::Filters};

/// The labels of a record.
pub(crate) type Labels = HashMap<String, String>;

/// The one snapshotter the fake has.
pub(crate) const SNAPSHOTTER: &str = "overlayfs";

/// The answer of a call the fake does not serve.
pub(crate) fn unserved<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented("the fake does not serve this call"))
}

/// One call the fake received: the namespace and the lease its headers
/// name.
pub(crate) struct Called {
    pub(crate) namespace: Option<String>,
    pub(crate) lease: Option<String>,
}

impl Called {
    /// The call's namespace. A call without one is refused as containerd
    /// refuses it, and so is a namespace that is not an identifier
    /// (containerd's source, `pkg/namespaces/context.go`).
    pub(crate) fn namespace(&self) -> Result<&str, Status> {
        let namespace = self
            .namespace
            .as_deref()
            .filter(|namespace| !namespace.is_empty())
            .ok_or_else(|| Status::failed_precondition("the call names no namespace"))?;
        identifier(namespace)?;
        Ok(namespace)
    }
}

/// Checks text against containerd's rule for an identifier: runs of letters
/// and digits joined by single `.`, `_`, or `-`, at most 76 characters
/// (containerd's source, `pkg/identifiers/validate.go`).
pub(crate) fn identifier(text: &str) -> Result<(), Status> {
    if text.is_empty() {
        return Err(Status::invalid_argument("an identifier is empty"));
    }
    if text.len() > 76 {
        return Err(Status::invalid_argument(format!(
            "identifier {text} is longer than 76 characters"
        )));
    }
    let runs_alphanumeric = text
        .split(['.', '_', '-'])
        .all(|run| !run.is_empty() && run.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    if runs_alphanumeric {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "identifier {quoted_text} must match ^[A-Za-z0-9]+(?:[._-](?:[A-Za-z0-9]+))*$: \
             invalid argument",
            quoted_text = go_quote(text)
        )))
    }
}

/// Checks a record's labels as containerd does: a label's key and value
/// together have at most 4096 bytes (containerd's source,
/// `pkg/labels/validate.go`). The refusal names the record's labels, as
/// `image.Labels`, and the key's first 64 bytes. containerd cuts a key
/// inside a character too, and the fake answers that as unimplemented.
pub(crate) fn labels(record: &str, labels: &Labels) -> Result<(), Status> {
    let Some((key, value)) = labels
        .iter()
        .find(|(key, value)| key.len() + value.len() > 4096)
    else {
        return Ok(());
    };
    let shown = key
        .get(..key.len().min(64))
        .ok_or_else(|| Status::unimplemented("the fake cuts no label's key inside a character"))?;
    Err(Status::invalid_argument(format!(
        "{record}.Labels: label key and value length ({} bytes) greater than maximum size \
         (4096 bytes), key: {shown}: invalid argument",
        key.len() + value.len()
    )))
}

/// Quotes text as Go's `%q` does (`strconv.Quote`): in double quotes, with
/// a backslash before `"` and `\`, and each control character written as an
/// escape. Go escapes every character that does not print, Unicode's format
/// characters among them, and matching that needs Unicode's category
/// tables. No message a test compares quotes such a character.
pub(crate) fn go_quote(text: &str) -> String {
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\u{7}' => quoted.push_str("\\a"),
            '\u{8}' => quoted.push_str("\\b"),
            '\u{c}' => quoted.push_str("\\f"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            '\u{b}' => quoted.push_str("\\v"),
            other if other.is_control() && u32::from(other) < 0x80 => {
                quoted.push_str(&format!("\\x{:02x}", u32::from(other)));
            }
            other if other.is_control() => {
                quoted.push_str(&format!("\\u{:04x}", u32::from(other)));
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// A count of bytes as the schema carries it.
pub(crate) fn size(bytes: usize) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// The labels containerd stores of those a call gives. containerd drops a
/// label whose value is empty (containerd's source,
/// `core/metadata/boltutil/helpers.go`, `writeMap`).
pub(crate) fn stored(labels: &Labels) -> Labels {
    labels
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Checks that a call names the snapshotter the fake has.
pub(crate) fn snapshotter(name: &str) -> Result<(), Status> {
    if name == SNAPSHOTTER {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "snapshotter {name} is not loaded"
        )))
    }
}

/// A blob a namespace holds: its labels there, and the times it came and
/// last changed.
#[derive(Clone, Default)]
pub(crate) struct Held {
    pub(crate) labels: Labels,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
}

/// A blob being uploaded.
#[derive(Default)]
pub(crate) struct Upload {
    pub(crate) data: Vec<u8>,
    /// The digest and size of a blob another namespace holds, where the
    /// upload was opened under that blob's digest. Such an upload holds no
    /// bytes of its own until a write copies the blob's bytes into it.
    pub(crate) shared: Option<(String, i64)>,
    /// The SHA-256 of the bytes so far, kept as they come.
    pub(crate) digester: Sha256,
    /// The upload was opened under no lease once. containerd then keeps it
    /// for a day, a time no test reaches, whatever lease it is opened under
    /// later (containerd's source, `core/metadata/content.go`).
    pub(crate) expires: bool,
    pub(crate) started_at: Timestamp,
    pub(crate) updated_at: Timestamp,
    /// The writer that has the upload open. No second writer may open it
    /// until that one's stream ends. An upload with shared bytes has no
    /// file to lock, so any writer may open it.
    pub(crate) writer: Option<u64>,
}

/// An image a pull can fetch: its manifest's media type, and its blobs with
/// the manifest first.
#[derive(Clone)]
pub(crate) struct Remote {
    pub(crate) media_type: String,
    pub(crate) blobs: Vec<Bytes>,
}

/// A lease and the resources it holds, each as its type and its id.
#[derive(Default)]
pub(crate) struct Lease {
    pub(crate) labels: Labels,
    pub(crate) created_at: Timestamp,
    pub(crate) resources: BTreeSet<(String, String)>,
}

/// A snapshot. A committed one can be a parent, and an active one a
/// container's layer.
pub(crate) struct Snapshot {
    pub(crate) parent: String,
    pub(crate) committed: bool,
    pub(crate) labels: Labels,
}

/// A container's task.
pub(crate) struct Task {
    pub(crate) pid: u32,
    pub(crate) status: ProcessStatus,
    pub(crate) exit_status: u32,
    pub(crate) exited_at: Option<Timestamp>,
}

/// One containerd namespace's records.
#[derive(Default)]
pub(crate) struct Namespace {
    /// containerd keeps the namespace: a call made it, or wrote a record
    /// into it. containerd keeps a namespace until a call deletes it, though
    /// it holds nothing (containerd's source, `core/metadata/namespaces.go`,
    /// `List`), and the fake serves no delete.
    pub(crate) exists: bool,
    pub(crate) labels: Labels,
    /// The blobs this namespace holds, by digest. The bytes are in the
    /// store all namespaces share.
    pub(crate) content: BTreeMap<String, Held>,
    pub(crate) uploads: BTreeMap<String, Upload>,
    /// The writers still streaming to uploads that were removed under them,
    /// by reference. containerd keeps such a writer's lock until its stream
    /// ends.
    pub(crate) orphaned: BTreeMap<String, u64>,
    pub(crate) images: BTreeMap<String, Image>,
    pub(crate) leases: BTreeMap<String, Lease>,
    /// Snapshots by key, every one in the fake's one snapshotter.
    pub(crate) snapshots: BTreeMap<String, Snapshot>,
    pub(crate) containers: BTreeMap<String, Container>,
    pub(crate) tasks: BTreeMap<String, Task>,
}

impl Namespace {
    /// Refuses a call that names a lease its namespace lacks, as containerd
    /// refuses it when it puts a resource on the lease (containerd's source,
    /// `core/metadata/leases.go`, `addIngestLease` and the like).
    pub(crate) fn leased(&self, called: &Called) -> Result<(), Status> {
        match &called.lease {
            Some(lease) if !self.leases.contains_key(lease) => {
                Err(Status::not_found("lease does not exist: not found"))
            }
            Some(_) | None => Ok(()),
        }
    }

    /// Puts a resource on the lease a call named. A call that names a lease
    /// its namespace lacks is refused.
    pub(crate) fn lease(
        &mut self,
        called: &Called,
        resource_type: &str,
        id: &str,
    ) -> Result<(), Status> {
        self.leased(called)?;
        if let Some(lease) = called
            .lease
            .as_ref()
            .and_then(|lease| self.leases.get_mut(lease))
        {
            lease
                .resources
                .insert((resource_type.to_owned(), id.to_owned()));
        }
        Ok(())
    }

    /// Takes a resource off the lease a call named, as containerd does when
    /// it commits, removes, or gives up the blob, upload, or snapshot the
    /// resource names (containerd's source, `core/metadata/leases.go`).
    /// Other leases keep it.
    pub(crate) fn unlease(&mut self, called: &Called, resource_type: &str, id: &str) {
        if let Some(lease) = called
            .lease
            .as_ref()
            .and_then(|lease| self.leases.get_mut(lease))
        {
            lease
                .resources
                .remove(&(resource_type.to_owned(), id.to_owned()));
        }
    }
}

/// A subscription to events.
struct Subscriber {
    filters: Filters,
    events: UnboundedSender<Envelope>,
}

/// Everything the fake keeps.
pub(crate) struct State {
    pub(crate) namespaces: BTreeMap<String, Namespace>,
    /// The bytes of every blob, by digest, whichever namespaces hold it.
    pub(crate) blobs: BTreeMap<String, Bytes>,
    /// The images a pull can fetch, by reference.
    pub(crate) remotes: BTreeMap<String, Remote>,
    subscribers: Vec<Subscriber>,
    /// The fake's clock, the source of every record's times. It moves on
    /// a second each time it is read, and never follows the wall clock.
    clock: i64,
    next_pid: u32,
    next_writer: u64,
}

impl State {
    fn new() -> State {
        State {
            namespaces: BTreeMap::new(),
            blobs: BTreeMap::new(),
            remotes: BTreeMap::new(),
            subscribers: Vec::new(),
            clock: 0,
            next_pid: 1000,
            next_writer: 0,
        }
    }

    /// A namespace's records, for a call that reads them.
    pub(crate) fn namespace(&self, name: &str) -> Option<&Namespace> {
        self.namespaces.get(name)
    }

    /// A namespace's records, for a call that writes them.
    pub(crate) fn namespace_mut(&mut self, name: &str) -> &mut Namespace {
        self.namespaces.entry(name.to_owned()).or_default()
    }

    /// The time on the fake's clock.
    pub(crate) fn now(&mut self) -> Timestamp {
        self.clock += 1;
        Timestamp {
            seconds: self.clock,
            nanos: 0,
        }
    }

    /// A process id no other task has.
    pub(crate) fn next_pid(&mut self) -> u32 {
        self.next_pid = self.next_pid.saturating_add(1);
        self.next_pid
    }

    /// A number no other writer of an upload has.
    pub(crate) fn next_writer(&mut self) -> u64 {
        self.next_writer = self.next_writer.saturating_add(1);
        self.next_writer
    }

    /// Ends everything a containerd that dies takes with it: every
    /// subscription, and every writer's hold on its upload.
    pub(crate) fn end(&mut self) {
        self.subscribers.clear();
        for namespace in self.namespaces.values_mut() {
            for upload in namespace.uploads.values_mut() {
                upload.writer = None;
            }
            namespace.orphaned.clear();
        }
    }

    /// Adds a subscription.
    pub(crate) fn subscribe(&mut self, filters: Filters, events: UnboundedSender<Envelope>) {
        self.subscribers.push(Subscriber { filters, events });
    }

    /// Sends an event to each subscription whose filters the event matches.
    pub(crate) fn publish(&mut self, namespace: &str, topic: &str, event: Any) {
        let envelope = Envelope {
            timestamp: Some(self.now()),
            namespace: namespace.to_owned(),
            topic: topic.to_owned(),
            event: Some(event),
        };
        self.subscribers.retain(|subscriber| {
            let matches = subscriber.filters.matches(|path| match path {
                [field] if field == "topic" => Some(envelope.topic.clone()),
                _ => None,
            });
            !matches || subscriber.events.send(envelope.clone()).is_ok()
        });
    }

    /// Sends an event of one of containerd's own types.
    pub(crate) fn publish_message(
        &mut self,
        namespace: &str,
        topic: &str,
        type_name: &str,
        message: &impl Message,
    ) {
        let event = Any {
            type_url: type_name.to_owned(),
            value: message.encode_to_vec(),
        };
        self.publish(namespace, topic, event);
    }
}

/// The state and the settings the fake's services share.
pub(crate) struct Shared {
    state: Mutex<State>,
    pub(crate) content_root: PathBuf,
    pub(crate) snapshots_root: PathBuf,
}

impl Shared {
    pub(crate) fn new(content_root: PathBuf, snapshots_root: PathBuf) -> Shared {
        Shared {
            state: Mutex::new(State::new()),
            content_root,
            snapshots_root,
        }
    }

    /// Locks the state. A test that panicked while it held the lock has
    /// already failed, so its state is used as it was left.
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs containerd's collector. containerd ends a lease at the wall
    /// clock's time, and so does the fake, so a test gives a lease an end
    /// long past or far ahead. Every other time the fake keeps is its own.
    pub(crate) fn collect(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                i128::try_from(since.as_nanos()).unwrap_or(i128::MAX)
            });
        collect(&mut self.lock(), now);
    }

    /// Reads a call's namespace and lease from its headers, and runs the
    /// collector first, as containerd's collector may run between any two
    /// calls.
    pub(crate) fn enter<T>(&self, request: &Request<T>) -> Called {
        let header = |name: &str| {
            request
                .metadata()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        self.collect();
        Called {
            namespace: header("containerd-namespace"),
            lease: header("containerd-lease"),
        }
    }
}
