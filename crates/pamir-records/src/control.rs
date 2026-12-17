//! The control role's records, and its state, `decide`, and `apply`. The role
//! keeps Pamir's config, every pod a caller started with its current spec,
//! and the last status each worker reported.

use imbl::{OrdMap, OrdSet};
use pamir_database::{BoxError, Decision, Migration, Record, Records, Write};
use prost::Message;

use crate::shared::{
    PodKey,
    schema::{NamespaceStatus, Pod, PodSpec, PodStatus, WorkerConfig, WorkerStatus},
};

mod decide;
mod migrations;
mod rules;

pub use decide::{
    AllStatuses, Configuration, ControlChange, ControlEffect, ControlRefusal, Removal, Start,
};
pub use rules::{
    Desired, Phase, SpecRefusal, check_spec, check_unset_by_caller, desired_pod, desired_pods,
    fill_namespace_config, fill_spec, fill_worker_config, next_removal, phase, removing_pods,
};

/// The control role's schema, generated from `proto/pamir/records/control`:
/// `Record`, which names every kind, and the control role's own messages.
pub use crate::generated::pamir::records::control as schema;
use schema::Namespace;

/// The control role's records: their schema, and how a change to them is
/// decided.
pub struct Control;

impl Records for Control {
    const NAME: &'static str = "control";
    const MIGRATIONS: &'static [Migration] = migrations::MIGRATIONS;
    type Record = ControlRecord;
    type State = ControlState;
    type Change = ControlChange;
    type Stored = Vec<ControlEffect>;
    type Refusal = ControlRefusal;

    fn decide(state: &ControlState, change: ControlChange) -> Decision<Self> {
        decide::decide(state, change)
    }

    fn apply(state: &mut ControlState, write: &Write<ControlRecord>, _commit: u64) {
        state.apply(write);
    }
}

/// The key of the worker's config, and of the worker's status.
const WORKER: &str = "worker";

/// One record of the control role: a variant for each kind, holding the kind's
/// message, as the schema's `Record` names them.
#[derive(Clone, Debug, PartialEq)]
pub enum ControlRecord {
    Namespace(Namespace),
    WorkerConfig(WorkerConfig),
    Pod(Pod),
    PodSpec(PodSpec),
    PodStatus(PodStatus),
    WorkerStatus(WorkerStatus),
    NamespaceStatus(NamespaceStatus),
}

/// A record's key within the control role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlKey {
    /// A namespace, by its name.
    Namespace(String),
    WorkerConfig,
    Pod(PodKey),
    /// A spec, by its id.
    PodSpec(String),
    /// A pod's status, by the pod's id.
    PodStatus(String),
    WorkerStatus,
    /// A namespace's status, by the namespace's name.
    NamespaceStatus(String),
}

impl Record for ControlRecord {
    type Key = ControlKey;
    const KINDS: &'static [&'static str] = &[
        "namespace",
        "worker_config",
        "pod",
        "pod_spec",
        "pod_status",
        "worker_status",
        "namespace_status",
    ];

    fn key(&self) -> ControlKey {
        match self {
            ControlRecord::Namespace(namespace) => ControlKey::Namespace(namespace_name(namespace)),
            ControlRecord::WorkerConfig(_) => ControlKey::WorkerConfig,
            ControlRecord::Pod(pod) => ControlKey::Pod(PodKey::of(pod)),
            ControlRecord::PodSpec(spec) => ControlKey::PodSpec(spec.id.clone()),
            ControlRecord::PodStatus(status) => ControlKey::PodStatus(status.pod_id.clone()),
            ControlRecord::WorkerStatus(_) => ControlKey::WorkerStatus,
            ControlRecord::NamespaceStatus(status) => {
                ControlKey::NamespaceStatus(status.namespace.clone())
            }
        }
    }

    fn place(key: &ControlKey) -> (&'static str, String) {
        match key {
            ControlKey::Namespace(name) => ("namespace", name.clone()),
            ControlKey::WorkerConfig => ("worker_config", WORKER.to_owned()),
            ControlKey::Pod(key) => ("pod", key.text()),
            ControlKey::PodSpec(id) => ("pod_spec", id.clone()),
            ControlKey::PodStatus(id) => ("pod_status", id.clone()),
            ControlKey::WorkerStatus => ("worker_status", WORKER.to_owned()),
            ControlKey::NamespaceStatus(name) => ("namespace_status", name.clone()),
        }
    }

    fn encode(&self) -> Vec<u8> {
        match self {
            ControlRecord::Namespace(namespace) => namespace.encode_to_vec(),
            ControlRecord::WorkerConfig(config) => config.encode_to_vec(),
            ControlRecord::Pod(pod) => pod.encode_to_vec(),
            ControlRecord::PodSpec(spec) => spec.encode_to_vec(),
            ControlRecord::PodStatus(status) => status.encode_to_vec(),
            ControlRecord::WorkerStatus(status) => status.encode_to_vec(),
            ControlRecord::NamespaceStatus(status) => status.encode_to_vec(),
        }
    }

    fn decode(kind: &str, _key: &str, value: &[u8]) -> Result<ControlRecord, BoxError> {
        Ok(match kind {
            "namespace" => ControlRecord::Namespace(Namespace::decode(value)?),
            "worker_config" => ControlRecord::WorkerConfig(WorkerConfig::decode(value)?),
            "pod" => ControlRecord::Pod(Pod::decode(value)?),
            "pod_spec" => ControlRecord::PodSpec(PodSpec::decode(value)?),
            "pod_status" => ControlRecord::PodStatus(PodStatus::decode(value)?),
            "worker_status" => ControlRecord::WorkerStatus(WorkerStatus::decode(value)?),
            "namespace_status" => ControlRecord::NamespaceStatus(NamespaceStatus::decode(value)?),
            other => return Err(format!("the control role keeps no kind `{other}`").into()),
        })
    }
}

/// A namespace's name, which its config holds.
pub fn namespace_name(namespace: &Namespace) -> String {
    namespace
        .namespace_config
        .as_ref()
        .map(|config| config.namespace.clone())
        .unwrap_or_default()
}

/// The state that the control role's decisions read: every record, and the
/// index `apply` keeps beside them. Each map is persistent, so a copy costs a
/// pointer.
#[derive(Clone, Debug, Default)]
pub struct ControlState {
    namespaces: OrdMap<String, Namespace>,
    worker_config: Option<WorkerConfig>,
    /// Every pod by its key, which orders a namespace's pods together.
    pods: OrdMap<PodKey, Pod>,
    /// Each pod's key, by the pod's id.
    pod_keys: OrdMap<String, PodKey>,
    specs: OrdMap<String, PodSpec>,
    pod_statuses: OrdMap<String, PodStatus>,
    worker_status: Option<WorkerStatus>,
    namespace_statuses: OrdMap<String, NamespaceStatus>,
    /// The pods that are over by their restart policy, by their namespace,
    /// each by the time from which it is over.
    over_pods: OrdMap<String, OrdSet<Over>>,
    /// Where each pod is in `over_pods`, by its id.
    over_places: OrdMap<String, (String, Over)>,
}

/// The time from which a pod is over, as seconds and nanoseconds, and its
/// key.
pub type Over = (i64, i32, PodKey);

impl ControlState {
    /// Every namespace, by its name.
    pub fn namespaces(&self) -> &OrdMap<String, Namespace> {
        &self.namespaces
    }

    /// The namespace named `name`.
    pub fn namespace(&self, name: &str) -> Option<&Namespace> {
        self.namespaces.get(name)
    }

    /// The config that belongs to no single namespace, as the admin socket sent
    /// it.
    pub fn worker_config(&self) -> Option<&WorkerConfig> {
        self.worker_config.as_ref()
    }

    /// Every pod, by its key.
    pub fn pods(&self) -> &OrdMap<PodKey, Pod> {
        &self.pods
    }

    /// The pod with the key `key`.
    pub fn pod(&self, key: &PodKey) -> Option<&Pod> {
        self.pods.get(key)
    }

    /// The pod with the id `id`.
    pub fn pod_by_id(&self, id: &str) -> Option<&Pod> {
        self.pod_keys.get(id).and_then(|key| self.pods.get(key))
    }

    /// The pods of the namespace named `namespace`.
    pub fn pods_of(&self, namespace: &str) -> impl Iterator<Item = &Pod> {
        let first = PodKey {
            namespace: namespace.to_owned(),
            name: String::new(),
        };
        self.pods
            .range(first..)
            .take_while(move |(key, _)| key.namespace == namespace)
            .map(|(_, pod)| pod)
    }

    /// The spec with the id `id`, with every default filled in.
    pub fn spec(&self, id: &str) -> Option<&PodSpec> {
        self.specs.get(id)
    }

    /// The last status the worker reported for the pod with the id `pod_id`.
    pub fn status(&self, pod_id: &str) -> Option<&PodStatus> {
        self.pod_statuses.get(pod_id)
    }

    /// The last status the worker reported for itself.
    pub fn worker_status(&self) -> Option<&WorkerStatus> {
        self.worker_status.as_ref()
    }

    /// The last status the worker reported for each namespace's config.
    pub fn namespace_statuses(&self) -> &OrdMap<String, NamespaceStatus> {
        &self.namespace_statuses
    }

    /// The pods that are over by their restart policy, by their namespace,
    /// each by the time from which it is over.
    pub fn over_pods(&self) -> &OrdMap<String, OrdSet<Over>> {
        &self.over_pods
    }

    /// Takes one write into the state. A record's index comes from the record
    /// alone, so writes may come in any order. Whether a pod is over depends
    /// on its pod, its spec, and its status, so it is worked out again after a
    /// write of any of them.
    fn apply(&mut self, write: &Write<ControlRecord>) {
        let pods = self.pods_written(write);
        self.write(write);
        for pod_id in pods {
            self.place_pod(&pod_id);
        }
    }

    /// The ids of the pods whose records `write` touches, before it is taken.
    fn pods_written(&self, write: &Write<ControlRecord>) -> Vec<String> {
        match write {
            Write::Put(ControlRecord::Pod(pod)) => {
                let replaced = self
                    .pods
                    .get(&PodKey::of(pod))
                    .map(|replaced| replaced.id.clone());
                replaced.into_iter().chain([pod.id.clone()]).collect()
            }
            Write::Put(ControlRecord::PodSpec(spec)) => vec![spec.pod_id.clone()],
            Write::Put(ControlRecord::PodStatus(status)) => vec![status.pod_id.clone()],
            Write::Remove(ControlKey::Pod(key)) => self
                .pods
                .get(key)
                .map(|pod| pod.id.clone())
                .into_iter()
                .collect(),
            Write::Remove(ControlKey::PodSpec(id)) => self
                .specs
                .get(id)
                .map(|spec| spec.pod_id.clone())
                .into_iter()
                .collect(),
            Write::Remove(ControlKey::PodStatus(id)) => vec![id.clone()],
            Write::Put(
                ControlRecord::Namespace(_)
                | ControlRecord::WorkerConfig(_)
                | ControlRecord::WorkerStatus(_)
                | ControlRecord::NamespaceStatus(_),
            )
            | Write::Remove(
                ControlKey::Namespace(_)
                | ControlKey::WorkerConfig
                | ControlKey::WorkerStatus
                | ControlKey::NamespaceStatus(_),
            ) => Vec::new(),
        }
    }

    /// Puts the pod with the id `pod_id` in `over_pods` where it is over, and
    /// takes it out where it is not.
    fn place_pod(&mut self, pod_id: &str) {
        if let Some((namespace, entry)) = self.over_places.remove(pod_id)
            && let Some(entries) = self.over_pods.get_mut(&namespace)
        {
            entries.remove(&entry);
            if entries.is_empty() {
                self.over_pods.remove(&namespace);
            }
        }
        let Some(pod) = self.pod_by_id(pod_id) else {
            return;
        };
        let Some(since) = rules::over(self, pod) else {
            return;
        };
        let namespace = pod.namespace.clone();
        let entry = (since.seconds, since.nanos, PodKey::of(pod));
        self.over_pods
            .entry(namespace.clone())
            .or_default()
            .insert(entry.clone());
        self.over_places
            .insert(pod_id.to_owned(), (namespace, entry));
    }

    fn write(&mut self, write: &Write<ControlRecord>) {
        match write {
            Write::Put(record) => match record {
                ControlRecord::Namespace(namespace) => {
                    self.namespaces
                        .insert(namespace_name(namespace), namespace.clone());
                }
                ControlRecord::WorkerConfig(config) => self.worker_config = Some(config.clone()),
                ControlRecord::Pod(pod) => {
                    let key = PodKey::of(pod);
                    if let Some(replaced) = self.pods.insert(key.clone(), pod.clone())
                        && replaced.id != pod.id
                    {
                        self.pod_keys.remove(&replaced.id);
                    }
                    self.pod_keys.insert(pod.id.clone(), key);
                }
                ControlRecord::PodSpec(spec) => {
                    self.specs.insert(spec.id.clone(), spec.clone());
                }
                ControlRecord::PodStatus(status) => {
                    self.pod_statuses
                        .insert(status.pod_id.clone(), status.clone());
                }
                ControlRecord::WorkerStatus(status) => self.worker_status = Some(status.clone()),
                ControlRecord::NamespaceStatus(status) => {
                    self.namespace_statuses
                        .insert(status.namespace.clone(), status.clone());
                }
            },
            Write::Remove(key) => match key {
                ControlKey::Namespace(name) => {
                    self.namespaces.remove(name);
                }
                ControlKey::WorkerConfig => self.worker_config = None,
                ControlKey::Pod(key) => {
                    if let Some(pod) = self.pods.remove(key) {
                        self.pod_keys.remove(&pod.id);
                    }
                }
                ControlKey::PodSpec(id) => {
                    self.specs.remove(id);
                }
                ControlKey::PodStatus(id) => {
                    self.pod_statuses.remove(id);
                }
                ControlKey::WorkerStatus => self.worker_status = None,
                ControlKey::NamespaceStatus(name) => {
                    self.namespace_statuses.remove(name);
                }
            },
        }
    }
}
