//! The control role's changes and how each is decided: a change to Pamir's
//! config, what callers ask of pods, and the control role's rule for what a
//! worker reports.

use std::{
    collections::BTreeSet,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_database::{Decision, Write};
use pamir_identifiers::{HostPath, Namespace as NamespaceName, PodName};
use prost_types::Timestamp;

use super::{
    Control, ControlKey, ControlRecord, ControlState,
    rules::{
        SpecRefusal, check_spec, check_unset_by_caller, ended, fill_namespace_config, fill_spec,
        fill_worker_config, is_removing, over,
    },
    schema::Namespace,
};
use crate::limits::{PastLimit, check_namespace_limits, check_worker_config_limits};
use crate::shared::{
    PodKey, has_netshim, in_turn,
    schema::{
        DesiredState, Manager, NamespaceStatus, Pod, PodRun, PodRunContainer, PodSpec, PodStatus,
        RestartPolicy, WorkerConfig, WorkerStatus, opening::Serves,
    },
};
use crate::{
    messages::{MessageError, registry, relay},
    netwall::netwall_config,
};

/// A change the control role is asked to store.
#[derive(Clone, Debug)]
pub enum ControlChange {
    /// A change to Pamir's config, stored whole or not at all.
    Configure(Configuration),
    /// A caller starts a pod.
    Start(Start),
    /// A caller restarts a pod, with a new spec or as it is.
    Restart {
        key: PodKey,
        spec: Option<PodSpec>,
        /// The id the new spec takes, where one came.
        spec_id: String,
    },
    /// A caller stops a pod.
    Stop { key: PodKey },
    /// A pod is to be removed. Its records go once its worker says it is gone.
    Remove { key: PodKey, by: Removal },
    /// A worker reported a pod's status.
    TakePodStatus(PodStatus),
    /// A worker reported the status of everything it has, at a full sync.
    TakeAllStatuses(AllStatuses),
    /// A worker said that a pod is gone. One that was being removed is gone, and
    /// any other is lost.
    TakeAbsence { pod_id: String },
    /// A worker reported its own status.
    TakeWorkerStatus(WorkerStatus),
    /// A worker reported the status of a namespace's config.
    TakeNamespaceStatus(NamespaceStatus),
}

/// A change to Pamir's config: namespaces put and removed, and the worker's
/// config where it changes.
#[derive(Clone, Debug, Default)]
pub struct Configuration {
    /// Each namespace put. The id in its config is one the role made for this
    /// change, so that `decide` draws nothing. A namespace that the change
    /// creates takes that id, and one that exists keeps its own.
    pub namespaces: Vec<Namespace>,
    pub removed_namespaces: Vec<String>,
    pub worker_config: Option<WorkerConfig>,
}

/// The status of everything a worker has, as it reports them at a full sync:
/// its own, each namespace's, and each pod's. A pod that is not among them, and
/// that the worker reported before, is lost.
#[derive(Clone, Debug)]
pub struct AllStatuses {
    pub worker: Option<WorkerStatus>,
    pub namespaces: Vec<NamespaceStatus>,
    pub pods: Vec<PodStatus>,
}

/// A caller's start of a pod. The role makes the pod's and the spec's ids,
/// so that `decide` draws nothing.
#[derive(Clone, Debug)]
pub struct Start {
    pub key: PodKey,
    pub manager: Manager,
    /// The spec as the caller sent it.
    pub spec: PodSpec,
    pub pod_id: String,
    pub spec_id: String,
    pub now: Timestamp,
}

/// Who asks for a pod's removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// A caller, which is refused unless the pod was stopped or is over.
    Caller,
    /// The control role's retention sweep, for a pod that is over, which is
    /// refused where the pod is not over, as after a restart.
    Retention,
}

/// An action that a stored change asks of the rest of the control role.
#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "an effect is moved once, from the thread that decides it to the loop"
)]
pub enum ControlEffect {
    /// Pamir's config changed, so what is made from it is made again: the
    /// namespaces' directories, and what the registry is told.
    ConfigChanged,
    /// The worker's config changed, so it is sent to the worker.
    SendWorkerConfig,
    /// A namespace's config changed, so it is sent to the worker.
    SendNamespaceConfig { namespace: String },
    /// A namespace was removed, so the worker is told to drop its config.
    SendNamespaceRemoved { namespace: String },
    /// What is asked of a pod changed, so it is sent to the worker.
    SendPod { pod_id: String },
    /// A pod is to be removed, or the store has no such pod, so the worker is
    /// told to remove it.
    SendPodRemoved { pod_id: String },
    /// A pod's records or status changed, so watchers are told.
    PodChanged { pod_id: String },
    /// A pod is gone from its worker, and so are its records. It comes with
    /// its last status, and with whether the worker lost it, and no one asked
    /// for its removal.
    PodRemoved {
        pod_id: String,
        status: Option<PodStatus>,
        lost: bool,
    },
    /// A start named a pod that is there with the same spec. It is answered with
    /// the pod as it stands, and nothing is written.
    AlreadyStarted { pod_id: String },
}

/// The control role's reasons for refusing a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlRefusal {
    /// No namespace has the name.
    NoNamespace { namespace: String },
    /// No pod has the key or the id.
    NoSuchPod { pod: String },
    /// A name is not one Pamir takes.
    BadName { name: String, reason: String },
    /// A pod with the name is there, with another spec or another manager.
    NameTaken { key: PodKey },
    /// The spec is refused.
    Spec(SpecRefusal),
    /// A field that Pamir sets was set.
    SetByPamir { field: String },
    /// A field that the change must set was left unset.
    Unset { field: String },
    /// A namespace to be removed holds a pod.
    NamespaceHoldsPods { namespace: String },
    /// One change names a namespace twice.
    NamedTwice { namespace: String },
    /// A workload user would be the host's root.
    WorkloadRoot { namespace: String },
    /// Two openings share a name, or two published ports an address and a
    /// port.
    Duplicate { what: String },
    /// A published port or an opening names no destination.
    NoDestination { what: String },
    /// A published port or an opening names a namespace that the change
    /// leaves without a record.
    NamesMissingNamespace { what: String, namespace: String },
    /// The pod was not stopped, and is not over.
    NotStopped { key: PodKey },
    /// The pod is being removed, and its name is free once it is gone.
    BeingRemoved { key: PodKey },
    /// The pod is not over, so its time is not up.
    NotOver { key: PodKey },
    /// The pod is at the last generation a pod has, which only a worker's
    /// status past every restart Pamir made gives it.
    LastGeneration { key: PodKey },
    /// Something that is made from the records could not be made from the
    /// change, such as what the registry is told of a namespace with two keys
    /// of one id.
    Unmakeable { what: String, reason: String },
    /// A field of the config holds more than its limit takes.
    PastLimit(PastLimit),
}

impl Display for ControlRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ControlRefusal::NoNamespace { namespace } => {
                write!(formatter, "no namespace is named `{namespace}`")
            }
            ControlRefusal::NoSuchPod { pod } => write!(formatter, "no pod is `{pod}`"),
            ControlRefusal::BadName { name, reason } => write!(formatter, "`{name}`: {reason}"),
            ControlRefusal::NameTaken { key } => write!(
                formatter,
                "the pod `{}` is there with another spec or manager: remove it first",
                key.text()
            ),
            ControlRefusal::Spec(refusal) => write!(formatter, "the spec is refused: {refusal}"),
            ControlRefusal::SetByPamir { field } => {
                write!(formatter, "`{field}` is set by Pamir")
            }
            ControlRefusal::Unset { field } => write!(formatter, "`{field}` is not set"),
            ControlRefusal::NamespaceHoldsPods { namespace } => write!(
                formatter,
                "the namespace `{namespace}` holds pods: it can be removed once they are gone"
            ),
            ControlRefusal::NamedTwice { namespace } => {
                write!(
                    formatter,
                    "the change names the namespace `{namespace}` twice"
                )
            }
            ControlRefusal::WorkloadRoot { namespace } => write!(
                formatter,
                "the workload user of `{namespace}` is the host's root: name another host uid \
                 and gid"
            ),
            ControlRefusal::Duplicate { what } => write!(formatter, "{what} is named twice"),
            ControlRefusal::NoDestination { what } => {
                write!(formatter, "{what} names no destination")
            }
            ControlRefusal::NamesMissingNamespace { what, namespace } => write!(
                formatter,
                "{what} names the namespace `{namespace}`, and after this change no namespace \
                 has that name"
            ),
            ControlRefusal::NotStopped { key } => write!(
                formatter,
                "the pod `{}` is to be running: stop it first",
                key.text()
            ),
            ControlRefusal::BeingRemoved { key } => {
                write!(formatter, "the pod `{}` is being removed", key.text())
            }
            ControlRefusal::NotOver { key } => {
                write!(formatter, "the pod `{}` is not over", key.text())
            }
            ControlRefusal::LastGeneration { key } => write!(
                formatter,
                "the pod `{}` is at the last generation a pod has: stop it, remove it, and \
                 start it again",
                key.text()
            ),
            ControlRefusal::Unmakeable { what, reason } => {
                write!(formatter, "{what} could not be made: {reason}")
            }
            ControlRefusal::PastLimit(past) => Display::fmt(past, formatter),
        }
    }
}

/// Decides one change against the state.
pub(super) fn decide(state: &ControlState, change: ControlChange) -> Decision<Control> {
    let mut decided = Decided::default();
    match change {
        ControlChange::Configure(configuration) => configure(state, &mut decided, configuration)?,
        ControlChange::Start(start) => self::start(state, &mut decided, start)?,
        ControlChange::Restart { key, spec, spec_id } => {
            restart(state, &mut decided, &key, spec, spec_id)?;
        }
        ControlChange::Stop { key } => {
            let pod = kept_pod_at(state, &key)?;
            if pod.desired_state() == DesiredState::Stopped {
                return Ok((Vec::new(), Vec::new()));
            }
            let mut stopped = pod.clone();
            stopped.set_desired_state(DesiredState::Stopped);
            decided.put(ControlRecord::Pod(stopped));
            decided.effect(ControlEffect::SendPod {
                pod_id: pod.id.clone(),
            });
            decided.effect(ControlEffect::PodChanged {
                pod_id: pod.id.clone(),
            });
        }
        ControlChange::Remove { key, by } => {
            let pod = pod_at(state, &key)?;
            match by {
                Removal::Caller => {
                    if is_removing(pod) {
                        return Ok((Vec::new(), Vec::new()));
                    }
                    let stopped = pod.desired_state() == DesiredState::Stopped;
                    if !stopped && over(state, pod).is_none() {
                        return Err(ControlRefusal::NotStopped { key });
                    }
                }
                Removal::Retention => {
                    if over(state, pod).is_none() {
                        return Err(ControlRefusal::NotOver { key });
                    }
                }
            }
            ask_for_removal(&mut decided, pod);
        }
        ControlChange::TakePodStatus(status) => take_status(state, &mut decided, status),
        ControlChange::TakeAllStatuses(statuses) => return take_all_statuses(state, statuses),
        ControlChange::TakeAbsence { pod_id } => take_absence(state, &mut decided, &pod_id),
        ControlChange::TakeWorkerStatus(status) => {
            if state.worker_status() != Some(&status) {
                decided.put(ControlRecord::WorkerStatus(status));
            }
        }
        ControlChange::TakeNamespaceStatus(status) => {
            if is_of_namespace(state, &status)
                && state.namespace_statuses().get(&status.namespace) != Some(&status)
            {
                decided.put(ControlRecord::NamespaceStatus(status));
            }
        }
    }
    Ok((decided.effects, decided.writes))
}

/// The writes and effects of one change, as it is decided.
#[derive(Default)]
struct Decided {
    writes: Vec<Write<ControlRecord>>,
    effects: Vec<ControlEffect>,
}

impl Decided {
    fn put(&mut self, record: ControlRecord) {
        self.writes.push(Write::Put(record));
    }

    fn remove(&mut self, key: ControlKey) {
        self.writes.push(Write::Remove(key));
    }

    fn effect(&mut self, effect: ControlEffect) {
        if !self.effects.contains(&effect) {
            self.effects.push(effect);
        }
    }
}

fn pod_at<'state>(
    state: &'state ControlState,
    key: &PodKey,
) -> Result<&'state Pod, ControlRefusal> {
    state
        .pod(key)
        .ok_or_else(|| ControlRefusal::NoSuchPod { pod: key.text() })
}

/// The pod at `key`, where it is not being removed.
fn kept_pod_at<'state>(
    state: &'state ControlState,
    key: &PodKey,
) -> Result<&'state Pod, ControlRefusal> {
    let pod = pod_at(state, key)?;
    if is_removing(pod) {
        return Err(ControlRefusal::BeingRemoved { key: key.clone() });
    }
    Ok(pod)
}

/// A change to the config: every namespace put and removed, and the worker's
/// config, each checked against the state the change leaves. A config's
/// generation rises where the part a worker is sent changes, to above any that
/// the worker reported. A store put back from an older copy may be below its
/// worker, whose last status would else stand for the new config.
fn configure(
    state: &ControlState,
    decided: &mut Decided,
    configuration: Configuration,
) -> Result<(), ControlRefusal> {
    let mut named = BTreeSet::new();
    for name in configuration
        .namespaces
        .iter()
        .map(super::namespace_name)
        .chain(configuration.removed_namespaces.iter().cloned())
    {
        if !named.insert(name.clone()) {
            return Err(ControlRefusal::NamedTwice { namespace: name });
        }
    }
    for name in &configuration.removed_namespaces {
        if state.namespace(name).is_none() {
            return Err(ControlRefusal::NoNamespace {
                namespace: name.clone(),
            });
        }
        if state.pods_of(name).next().is_some() {
            return Err(ControlRefusal::NamespaceHoldsPods {
                namespace: name.clone(),
            });
        }
    }
    let mut kept: BTreeSet<String> = state
        .namespaces()
        .keys()
        .filter(|name| !configuration.removed_namespaces.contains(name))
        .cloned()
        .collect();
    let mut puts = Vec::new();
    for mut namespace in configuration.namespaces {
        let mut config = namespace.namespace_config.take().unwrap_or_default();
        let name = config.namespace.clone();
        if let Err(error) = NamespaceName::from_str(&name) {
            return Err(ControlRefusal::BadName {
                name,
                reason: error.to_string(),
            });
        }
        if config.generation != 0 {
            return Err(ControlRefusal::SetByPamir {
                field: "namespace_config.generation".to_owned(),
            });
        }
        if config.id.is_empty() {
            return Err(ControlRefusal::Unset {
                field: "namespace_config.id".to_owned(),
            });
        }
        if config
            .workload_user
            .as_ref()
            .is_some_and(|user| user.host_uid == 0 || user.host_gid == 0)
        {
            return Err(ControlRefusal::WorkloadRoot { namespace: name });
        }
        if let Some(user) = &config.workload_user {
            for (field, id) in [("uid", user.uid), ("gid", user.gid)] {
                if id.is_none() {
                    return Err(ControlRefusal::Unset {
                        field: format!("namespace_config.workload_user.{field}"),
                    });
                }
            }
        }
        for prefix in &config.host_path_prefixes {
            if let Err(error) = HostPath::from_str(prefix) {
                return Err(ControlRefusal::BadName {
                    name: prefix.clone(),
                    reason: error.to_string(),
                });
            }
        }
        for (field, callers) in [
            ("namespace_config.api_callers.manager", &config.api_callers),
            (
                "namespace_config.registry_callers.manager",
                &config.registry_callers,
            ),
        ] {
            if callers
                .iter()
                .any(|caller| caller.manager() == Manager::Unspecified)
            {
                return Err(ControlRefusal::Unset {
                    field: field.to_owned(),
                });
            }
        }
        let held = state
            .namespace(&name)
            .and_then(|held| held.namespace_config.clone());
        match held {
            Some(held) => {
                config.id.clone_from(&held.id);
                config.generation = held.generation;
                if config != held {
                    let reported = state
                        .namespace_statuses()
                        .get(&name)
                        .map_or(0, |status| status.generation);
                    config.generation = held.generation.max(reported).saturating_add(1);
                    decided.effect(ControlEffect::SendNamespaceConfig {
                        namespace: name.clone(),
                    });
                }
            }
            None => {
                config.generation = 1;
                decided.effect(ControlEffect::SendNamespaceConfig {
                    namespace: name.clone(),
                });
            }
        }
        kept.insert(name.clone());
        namespace.namespace_config = Some(config);
        if state.namespace(&name) != Some(&namespace) {
            check_namespace(&namespace)?;
            puts.push(namespace);
        }
    }
    let worker_config = match configuration.worker_config {
        Some(mut config) => {
            if config.generation != 0 {
                return Err(ControlRefusal::SetByPamir {
                    field: "worker_config.generation".to_owned(),
                });
            }
            check_worker_config_limits(&config).map_err(ControlRefusal::PastLimit)?;
            check_worker_config(&config, &kept)?;
            let filled = fill_worker_config(&config);
            workable(
                || "what the relay is told of the machine".to_owned(),
                relay::machine(&filled),
            )?;
            workable(
                || "the netwall's tables".to_owned(),
                netwall_config(&filled),
            )?;
            let held = state.worker_config();
            config.generation = held.map_or(0, |held| held.generation);
            if held.is_none_or(|held| {
                let mut compared = held.clone();
                compared.generation = config.generation;
                compared != config
            }) {
                let reported = state.worker_status().map_or(0, |status| status.generation);
                config.generation = config.generation.max(reported).saturating_add(1);
                decided.effect(ControlEffect::SendWorkerConfig);
                Some(config)
            } else {
                None
            }
        }
        None => {
            if let Some(held) = state.worker_config() {
                check_worker_config(held, &kept)?;
            }
            None
        }
    };
    for namespace in puts {
        decided.put(ControlRecord::Namespace(namespace));
    }
    if let Some(config) = worker_config {
        decided.put(ControlRecord::WorkerConfig(config));
    }
    for name in configuration.removed_namespaces {
        decided.remove(ControlKey::Namespace(name.clone()));
        if state.namespace_statuses().contains_key(&name) {
            decided.remove(ControlKey::NamespaceStatus(name.clone()));
        }
        decided.effect(ControlEffect::SendNamespaceRemoved { namespace: name });
    }
    if !decided.writes.is_empty() {
        decided.effect(ControlEffect::ConfigChanged);
    }
    Ok(())
}

/// Refuses a namespace past the limits, or one that the registry or the relay
/// could not be told of, filled in as a worker is sent it. A config that is
/// stored is then one that every message of it can be made from.
fn check_namespace(namespace: &Namespace) -> Result<(), ControlRefusal> {
    check_namespace_limits(namespace).map_err(ControlRefusal::PastLimit)?;
    let name = super::namespace_name(namespace);
    workable(
        || format!("what the registry is told of `{name}`"),
        registry::namespace(namespace),
    )?;
    workable(
        || format!("what the relay is told of `{name}`"),
        relay::namespace(&fill_namespace_config(
            &namespace.namespace_config.clone().unwrap_or_default(),
        )),
    )
}

/// Refuses a pod that the relay could not be told of from `spec`, filled in,
/// for any run of it. The run is a stand-in that holds what is checked of a
/// run: the spec's containers, and netshim's wire format where the pod has a
/// netshim. A pair of addresses gives only an address, so the stand-in has
/// none.
fn check_relay_pod(pod: &Pod, spec: &PodSpec) -> Result<(), ControlRefusal> {
    let run = PodRun {
        number: 1,
        pod_id: pod.id.clone(),
        generation: pod.generation,
        spec_id: spec.id.clone(),
        netshim_wire_format: has_netshim(spec).then_some(1),
        containers: spec
            .containers
            .iter()
            .map(|container| PodRunContainer {
                name: container.name.clone(),
                ..PodRunContainer::default()
            })
            .collect(),
        ..PodRun::default()
    };
    workable(
        || {
            format!(
                "what the relay is told of the pod `{}`",
                PodKey::of(pod).text()
            )
        },
        relay::pod(pod, &run, spec, ""),
    )
}

/// Refuses a change where `what` could not be worked out from it.
fn workable<T>(
    what: impl FnOnce() -> String,
    worked: Result<T, MessageError>,
) -> Result<(), ControlRefusal> {
    worked
        .map(drop)
        .map_err(|error| ControlRefusal::Unmakeable {
            what: what(),
            reason: error.to_string(),
        })
}

/// Holds the worker's config to the namespaces that will exist: no two
/// openings share a name, no two published ports an address and a port, and
/// each names a namespace that exists.
fn check_worker_config(
    config: &WorkerConfig,
    namespaces: &BTreeSet<String>,
) -> Result<(), ControlRefusal> {
    let mut openings = BTreeSet::new();
    for opening in &config.openings {
        if opening.name.is_empty() {
            return Err(ControlRefusal::Unset {
                field: "openings.name".to_owned(),
            });
        }
        if !openings.insert(opening.name.as_str()) {
            return Err(ControlRefusal::Duplicate {
                what: format!("the opening `{}`", opening.name),
            });
        }
        let named = match &opening.serves {
            Some(Serves::Namespace(namespace)) => Some(namespace),
            Some(Serves::OperatorPod(pod)) => Some(&pod.namespace),
            Some(Serves::EveryPod(_)) | None => None,
        };
        if let Some(namespace) = named
            && !namespaces.contains(namespace)
        {
            return Err(ControlRefusal::NamesMissingNamespace {
                what: format!("the opening `{}`", opening.name),
                namespace: namespace.clone(),
            });
        }
    }
    let mut ports = BTreeSet::new();
    for port in &config.published_ports {
        if !ports.insert((port.address.as_str(), port.port)) {
            return Err(ControlRefusal::Duplicate {
                what: format!("the published port {}:{}", port.address, port.port),
            });
        }
        if !namespaces.contains(&port.namespace) {
            return Err(ControlRefusal::NamesMissingNamespace {
                what: format!("the published port {}:{}", port.address, port.port),
                namespace: port.namespace.clone(),
            });
        }
        if port.to.is_none() {
            return Err(ControlRefusal::NoDestination {
                what: format!("the published port {}:{}", port.address, port.port),
            });
        }
    }
    for opening in &config.openings {
        if opening.serves.is_none() {
            return Err(ControlRefusal::NoDestination {
                what: format!("the opening `{}`", opening.name),
            });
        }
    }
    Ok(())
}

/// A caller's start: a new pod at generation 1 with its spec, or, where a pod
/// runs under the name with the same spec, the pod as it stands.
fn start(state: &ControlState, decided: &mut Decided, start: Start) -> Result<(), ControlRefusal> {
    let Start {
        key,
        manager,
        spec,
        pod_id,
        spec_id,
        now,
    } = start;
    if let Err(error) = PodName::from_str(&key.name) {
        return Err(ControlRefusal::BadName {
            name: key.name,
            reason: error.to_string(),
        });
    }
    let namespace = state
        .namespace(&key.namespace)
        .ok_or_else(|| ControlRefusal::NoNamespace {
            namespace: key.namespace.clone(),
        })?;
    // A start sent again is answered with the pod as it stands, even where
    // the namespace's limits no longer allow its spec, so the spec is compared
    // before it is checked. A field that Pamir sets is refused first, since no
    // start of a pod sets it.
    check_unset_by_caller(&spec).map_err(ControlRefusal::Spec)?;
    if let Some(held) = state.pod(&key) {
        if is_removing(held) {
            return Err(ControlRefusal::BeingRemoved { key });
        }
        let same = held.manager() == manager
            && state.spec(&held.spec_id).is_some_and(|stored| {
                let sent = PodSpec {
                    id: held.spec_id.clone(),
                    pod_id: held.id.clone(),
                    ..spec
                };
                fill_spec(&sent, namespace) == *stored
            });
        if !same {
            return Err(ControlRefusal::NameTaken { key });
        }
        decided.effect(ControlEffect::AlreadyStarted {
            pod_id: held.id.clone(),
        });
        return Ok(());
    }
    check_spec(&spec, manager, namespace).map_err(ControlRefusal::Spec)?;
    let spec = PodSpec {
        id: spec_id.clone(),
        pod_id: pod_id.clone(),
        ..spec
    };
    let pod = Pod {
        namespace: key.namespace,
        name: key.name,
        id: pod_id.clone(),
        manager: manager.into(),
        generation: 1,
        spec_id: spec_id.clone(),
        desired_state: DesiredState::Running.into(),
        created_at: Some(now),
    };
    let filled = fill_spec(&spec, namespace);
    check_relay_pod(&pod, &filled)?;
    decided.put(ControlRecord::Pod(pod));
    decided.put(ControlRecord::PodSpec(filled));
    decided.effect(ControlEffect::SendPod {
        pod_id: pod_id.clone(),
    });
    decided.effect(ControlEffect::PodChanged { pod_id });
    Ok(())
}

/// A caller's restart: the pod's next generation, to be running, with a new
/// spec that replaces the one before where one came.
fn restart(
    state: &ControlState,
    decided: &mut Decided,
    key: &PodKey,
    spec: Option<PodSpec>,
    spec_id: String,
) -> Result<(), ControlRefusal> {
    let held = kept_pod_at(state, key)?;
    let mut pod = held.clone();
    pod.generation = held
        .generation
        .checked_add(1)
        .ok_or_else(|| ControlRefusal::LastGeneration { key: key.clone() })?;
    pod.set_desired_state(DesiredState::Running);
    if let Some(spec) = spec {
        let namespace =
            state
                .namespace(&pod.namespace)
                .ok_or_else(|| ControlRefusal::NoNamespace {
                    namespace: pod.namespace.clone(),
                })?;
        check_spec(&spec, held.manager(), namespace).map_err(ControlRefusal::Spec)?;
        let spec = PodSpec {
            id: spec_id.clone(),
            pod_id: pod.id.clone(),
            ..spec
        };
        let filled = fill_spec(&spec, namespace);
        pod.spec_id = spec_id;
        check_relay_pod(&pod, &filled)?;
        decided.remove(ControlKey::PodSpec(held.spec_id.clone()));
        decided.put(ControlRecord::PodSpec(filled));
    }
    let pod_id = pod.id.clone();
    decided.put(ControlRecord::Pod(pod));
    decided.effect(ControlEffect::SendPod {
        pod_id: pod_id.clone(),
    });
    decided.effect(ControlEffect::PodChanged { pod_id });
    Ok(())
}

/// Removes every record of a pod that no worker has: the pod, its spec, and
/// its status. A pod leaves the records only here: once its worker said that
/// it is gone, or where its worker `lost` it.
fn gone(state: &ControlState, decided: &mut Decided, pod: &Pod, lost: bool) {
    decided.remove(ControlKey::Pod(PodKey::of(pod)));
    decided.remove(ControlKey::PodSpec(pod.spec_id.clone()));
    let status = state.status(&pod.id);
    if status.is_some() {
        decided.remove(ControlKey::PodStatus(pod.id.clone()));
    }
    decided.effect(ControlEffect::PodRemoved {
        pod_id: pod.id.clone(),
        status: status.cloned(),
        lost,
    });
}

/// Marks a pod as being removed, and tells its worker to remove it. The pod's
/// records, its name among them, stay until the worker says that the pod is
/// gone.
fn ask_for_removal(decided: &mut Decided, pod: &Pod) {
    let mut removing = pod.clone();
    removing.set_desired_state(DesiredState::Removed);
    decided.put(ControlRecord::Pod(removing));
    decided.effect(ControlEffect::SendPodRemoved {
        pod_id: pod.id.clone(),
    });
    decided.effect(ControlEffect::PodChanged {
        pod_id: pod.id.clone(),
    });
}

/// The control role's rule for a pod's status that a worker reports. A pod
/// being removed asks for nothing more: its removal was sent when it was
/// stored, and is sent again at each full sync.
fn take_status(state: &ControlState, decided: &mut Decided, status: PodStatus) {
    let Some(pod) = state.pod_by_id(&status.pod_id) else {
        decided.effect(ControlEffect::SendPodRemoved {
            pod_id: status.pod_id,
        });
        return;
    };
    let pod_id = pod.id.clone();
    if status.generation > pod.generation && !is_removing(pod) {
        // The worker ran what this store never asked, which follows only from
        // an older copy of the store put back. The pod is to be as this store
        // has it: restarted, or stopped where this store has it stopped.
        let mut ahead = pod.clone();
        ahead.generation = status.generation.saturating_add(1);
        decided.put(ControlRecord::Pod(ahead));
        decided.effect(ControlEffect::SendPod {
            pod_id: pod_id.clone(),
        });
    }
    // The worker runs a pod that is to be stopped, or the reverse. It may
    // only have yet to take what was asked, but asking twice changes nothing.
    if status.generation == pod.generation
        && status.desired_state() != pod.desired_state()
        && status.desired_state() != DesiredState::Removed
        && !is_removing(pod)
    {
        decided.effect(ControlEffect::SendPod {
            pod_id: pod_id.clone(),
        });
    }
    let ends = !is_removing(pod)
        && state
            .spec(&pod.spec_id)
            .is_some_and(|spec| spec.auto_remove)
        && ended(pod, &status).is_some();
    if state.status(&pod_id) != Some(&status) {
        decided.put(ControlRecord::PodStatus(status));
        decided.effect(ControlEffect::PodChanged {
            pod_id: pod_id.clone(),
        });
    }
    if ends {
        ask_for_removal(decided, pod);
    }
}

/// Whether `status` is of a namespace the store holds, and not of one that was
/// removed and had the same name.
fn is_of_namespace(state: &ControlState, status: &NamespaceStatus) -> bool {
    state
        .namespace(&status.namespace)
        .and_then(|namespace| namespace.namespace_config.as_ref())
        .is_some_and(|config| config.id == status.namespace_id)
}

/// All of a worker's statuses, as one change: each taken, and then the one rule
/// applied to each pod that is not among them. That a pod being removed is not
/// among them says nothing, since the worker may have the pod yet to store. The
/// worker is asked for the removal again, and says itself that the pod is gone.
/// The stored status of a namespace that is not among them goes, since the
/// worker does not hold the config it is of.
fn take_all_statuses(state: &ControlState, statuses: AllStatuses) -> Decision<Control> {
    let held: BTreeSet<String> = statuses
        .namespaces
        .iter()
        .filter(|status| is_of_namespace(state, status))
        .map(|status| status.namespace.clone())
        .collect();
    let named: BTreeSet<&str> = statuses
        .pods
        .iter()
        .map(|status| status.pod_id.as_str())
        .collect();
    let absent: Vec<ControlChange> = state
        .pods()
        .values()
        .filter(|pod| !named.contains(pod.id.as_str()) && !is_removing(pod))
        .map(|pod| ControlChange::TakeAbsence {
            pod_id: pod.id.clone(),
        })
        .collect();
    let changes = statuses
        .worker
        .map(ControlChange::TakeWorkerStatus)
        .into_iter()
        .chain(
            statuses
                .namespaces
                .into_iter()
                .map(ControlChange::TakeNamespaceStatus),
        )
        .chain(statuses.pods.into_iter().map(ControlChange::TakePodStatus))
        .chain(absent)
        .collect();
    let (effects, mut writes) = in_turn::<Control, ControlEffect, _>(state, changes, effect_key)?;
    writes.extend(
        state
            .namespace_statuses()
            .keys()
            .filter(|namespace| !held.contains(*namespace))
            .map(|namespace| Write::Remove(ControlKey::NamespaceStatus(namespace.clone()))),
    );
    Ok((effects, writes))
}

/// The key that tells two effects apart: their kind, and what they name. The
/// effect that carries a [`PodStatus`] names the pod, since a change removes a
/// pod once.
fn effect_key(effect: &ControlEffect) -> (&'static str, String) {
    match effect {
        ControlEffect::ConfigChanged => ("config changed", String::new()),
        ControlEffect::SendWorkerConfig => ("send worker config", String::new()),
        ControlEffect::SendNamespaceConfig { namespace } => {
            ("send namespace config", namespace.clone())
        }
        ControlEffect::SendNamespaceRemoved { namespace } => {
            ("send namespace removed", namespace.clone())
        }
        ControlEffect::SendPod { pod_id } => ("send pod", pod_id.clone()),
        ControlEffect::SendPodRemoved { pod_id } => ("send pod removed", pod_id.clone()),
        ControlEffect::PodChanged { pod_id } => ("pod changed", pod_id.clone()),
        ControlEffect::PodRemoved { pod_id, .. } => ("pod removed", pod_id.clone()),
        ControlEffect::AlreadyStarted { pod_id } => ("already started", pod_id.clone()),
    }
}

/// The one rule for a pod that a worker does not have: it said that the pod is
/// gone, or a pod that is not being removed was not among all of its statuses.
/// A pod being removed is gone. A pod the worker has not reported is still
/// asked for, since the worker most likely never had it. One it reported was
/// lost with the worker's store. A pod that restarts by itself is then asked
/// for again, with its spec, to run or to be stopped. Any other may have done
/// its work, so it is not run again, and its records are removed. That holds
/// also where the worker never reported its last restart, since nothing tells
/// whether that ran.
fn take_absence(state: &ControlState, decided: &mut Decided, pod_id: &str) {
    let Some(pod) = state.pod_by_id(pod_id) else {
        return;
    };
    if is_removing(pod) {
        gone(state, decided, pod, false);
        return;
    }
    if state.status(pod_id).is_none() {
        return;
    }
    if state
        .spec(&pod.spec_id)
        .is_none_or(|spec| spec.restart() != RestartPolicy::Always)
    {
        gone(state, decided, pod, true);
        return;
    }
    decided.remove(ControlKey::PodStatus(pod_id.to_owned()));
    decided.effect(ControlEffect::SendPod {
        pod_id: pod_id.to_owned(),
    });
    decided.effect(ControlEffect::PodChanged {
        pod_id: pod_id.to_owned(),
    });
}
