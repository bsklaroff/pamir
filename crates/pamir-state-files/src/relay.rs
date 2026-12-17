//! The files pamird writes for the relay under `/run/pamir/relay`: one for
//! each pod, one for each namespace, and one for the machine.
//!
//! A pod's file holds what the relay needs of the pod and no more. It is not
//! the pod's spec, since a spec may hold the pod's environment. It holds names
//! and no path: the relay works out where the pod's things are with
//! [`crate::paths`].

use std::{
    fmt::{self, Display, Formatter},
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU16,
    str::FromStr,
};

use pamir_identifiers::{self as name, ContainerName, PodName, SocketName};
use serde::{Deserialize, Serialize};

use crate::{
    Caller, FileNameError, Label, Labels, Manager, RELAY_VERSION, ReadError, Run, ShapeError, Who,
    WriteError, error::refused, file_name, json, set,
};

/// The name of a file in the relay's directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Name {
    /// A pod's file, `pod.<namespace>.<pod>.json`.
    Pod {
        namespace: name::Namespace,
        pod: PodName,
    },
    /// A namespace's file, `namespace.<namespace>.json`.
    Namespace(name::Namespace),
    /// The machine's file, `machine.json`.
    Machine,
}

impl TryFrom<&[u8]> for Name {
    type Error = FileNameError;

    fn try_from(bytes: &[u8]) -> Result<Self, FileNameError> {
        match file_name::parts(bytes)?.as_slice() {
            [b"pod", namespace, pod] => Ok(Self::Pod {
                namespace: file_name::namespace(namespace)?,
                pod: file_name::pod(pod)?,
            }),
            [b"namespace", namespace] => Ok(Self::Namespace(file_name::namespace(namespace)?)),
            [b"machine"] => Ok(Self::Machine),
            [b"pod" | b"namespace" | b"machine", ..] => Err(FileNameError::Count),
            _ => Err(FileNameError::Kind),
        }
    }
}

impl FromStr for Name {
    type Err = FileNameError;

    fn from_str(text: &str) -> Result<Self, FileNameError> {
        Self::try_from(text.as_bytes())
    }
}

impl Display for Name {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pod { namespace, pod } => file_name::join(formatter, &[&"pod", namespace, pod]),
            Self::Namespace(namespace) => file_name::join(formatter, &[&"namespace", namespace]),
            Self::Machine => file_name::join(formatter, &[&"machine"]),
        }
    }
}

/// A listener of a pod of the same namespace: an egress proxy, the target of an
/// upstream, or where a published port leads.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PodListener {
    pub pod: PodName,
    pub listener: SocketName,
}

/// The pod's netshim. It carries the pod's connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Netshim {
    /// The version of the wire format the netshim speaks. It is kept as a
    /// number, so that a version the relay does not speak is read, and
    /// answered as failed.
    pub wire_format: u8,
}

/// The form of a listener: a path, whose connections the relay stamps, or a
/// port, whose connections it does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListenerForm {
    Path,
    Port,
}

/// One of the pod's sockets, and who may open it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Listener {
    name: SocketName,
    form: ListenerForm,
    callers: Vec<Caller>,
}

impl Listener {
    /// Sorts the callers. Fails if two are one.
    pub fn new(
        name: SocketName,
        form: ListenerForm,
        mut callers: Vec<Caller>,
    ) -> Result<Self, ShapeError> {
        set::sort(&mut callers, "callers", Ord::cmp, ToString::to_string)?;
        Ok(Self {
            name,
            form,
            callers,
        })
    }

    pub fn name(&self) -> &SocketName {
        &self.name
    }

    pub fn form(&self) -> ListenerForm {
        self.form
    }

    pub fn callers(&self) -> &[Caller] {
        &self.callers
    }
}

/// One of a namespace's own sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NamespaceSocket {
    /// The management API, `api.sock`.
    Api,
    /// The registry, `registry.sock`.
    Registry,
}

/// The target of an upstream.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// One pod's listener.
    Listener(PodListener),
    /// The listener of this name in every pod of the namespace that lists
    /// this pod as a caller.
    Listeners(SocketName),
    /// One of the namespace's own sockets.
    Namespace(NamespaceSocket),
}

/// A socket the pod's programs open. netshim keeps a file in the pod for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Upstream {
    pub name: SocketName,
    pub to: Target,
}

/// The parts of a pod's file, before [`Pod::new`] checks them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodParts {
    /// The pod's namespace, its name, and its run number. The run's socket
    /// directory, its FIFOs, its output, and its status are each named by it.
    pub run: Run,
    pub manager: Manager,
    pub labels: Labels,
    /// `None` for a pod with no netshim. Such a pod has no socket directory,
    /// and so no egress proxy, listener, or upstream.
    pub netshim: Option<Netshim>,
    pub egress_proxy: Option<PodListener>,
    pub listeners: Vec<Listener>,
    pub upstreams: Vec<Upstream>,
    /// The pod's containers. netshim is not among them.
    pub containers: Vec<ContainerName>,
    /// An `internet` pod's address. The relay tells by it whose DNS query it is
    /// reading.
    pub address: Option<Ipv4Addr>,
}

/// A pod's file, `pod.<namespace>.<pod>.json`. Every [`Pod`] has passed
/// [`Pod::new`]'s checks, so the relay can carry for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pod(PodParts);

impl Pod {
    /// The most bytes a pod's file has.
    pub const MAXIMUM_LENGTH: usize = 1024 * 1024;

    /// Sorts the listeners, the upstreams, and the containers. Fails if any two
    /// of the listeners and upstreams share a name, since they share
    /// `/run/pod`; if two containers share one; if a pod with no netshim has an
    /// egress proxy, a listener, or an upstream; or if the pod's egress proxy
    /// or an upstream leads to the pod itself.
    pub fn new(mut parts: PodParts) -> Result<Self, ShapeError> {
        set::sort(
            &mut parts.listeners,
            "listeners",
            |first, second| first.name.cmp(&second.name),
            |listener| listener.name.to_string(),
        )?;
        set::sort(
            &mut parts.upstreams,
            "upstreams",
            |first, second| first.name.cmp(&second.name),
            |upstream| upstream.name.to_string(),
        )?;
        set::sort(
            &mut parts.containers,
            "containers",
            Ord::cmp,
            ToString::to_string,
        )?;
        let mut names: Vec<&SocketName> = parts
            .listeners
            .iter()
            .map(|listener| &listener.name)
            .chain(parts.upstreams.iter().map(|upstream| &upstream.name))
            .collect();
        set::sort(
            &mut names,
            "listeners and upstreams",
            Ord::cmp,
            ToString::to_string,
        )?;
        let carries = parts.egress_proxy.is_some()
            || !parts.listeners.is_empty()
            || !parts.upstreams.is_empty();
        if carries && parts.netshim.is_none() {
            return Err(ShapeError::NoNetshim);
        }
        let to_itself = parts
            .egress_proxy
            .iter()
            .chain(
                parts
                    .upstreams
                    .iter()
                    .filter_map(|upstream| match &upstream.to {
                        Target::Listener(listener) => Some(listener),
                        Target::Listeners(_) | Target::Namespace(_) => None,
                    }),
            )
            .any(|listener| listener.pod == parts.run.pod);
        if to_itself {
            return Err(ShapeError::Itself);
        }
        Ok(Self(parts))
    }

    pub fn parts(&self) -> &PodParts {
        &self.0
    }

    pub fn into_parts(self) -> PodParts {
        self.0
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    /// Reads the file named for `namespace` and `pod`. It refuses a file that
    /// says it is for another pod.
    pub fn read(
        bytes: &[u8],
        namespace: &name::Namespace,
        pod: &PodName,
    ) -> Result<Self, ReadError> {
        json::read(
            bytes,
            RELAY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: PodJson| file.into_pod(namespace, pod),
            Self::json,
        )
        .map_err(|error| error.with_run_number(|| json::run_number(bytes)))
    }

    fn json(&self) -> PodJson {
        let parts = &self.0;
        PodJson {
            version: RELAY_VERSION,
            run_number: parts.run.number.to_string(),
            namespace: parts.run.namespace.to_string(),
            pod: parts.run.pod.to_string(),
            manager: parts.manager.into(),
            labels: labels_json(&parts.labels),
            netshim_wire_format: parts.netshim.map(|netshim| netshim.wire_format),
            egress_proxy: parts.egress_proxy.as_ref().map(PodListenerJson::from),
            listeners: parts.listeners.iter().map(ListenerJson::from).collect(),
            upstreams: parts.upstreams.iter().map(UpstreamJson::from).collect(),
            containers: parts.containers.iter().map(ToString::to_string).collect(),
            address: parts.address,
        }
    }
}

/// The parts of a namespace's file, before [`Namespace::new`] checks them.
/// The two caller lists are named fields so that the code that builds the
/// file cannot give one in the other's place: that would grant the
/// registry's callers the management API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceParts {
    pub namespace: name::Namespace,
    /// Who may open the namespace's management API, through an upstream.
    pub api_callers: Vec<Caller>,
    /// Who may open the namespace's registry, through an upstream.
    pub registry_callers: Vec<Caller>,
    /// Where the namespace's `internet` pods' queries go, in the order to try.
    /// Empty is the host's resolver.
    pub resolvers: Vec<IpAddr>,
    /// The most connections one tenant pod of the namespace holds open.
    pub pod_connection_limit: u32,
}

/// A namespace's file, `namespace.<namespace>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace(NamespaceParts);

impl Namespace {
    /// The most bytes a namespace's file has.
    pub const MAXIMUM_LENGTH: usize = 1024 * 1024;

    /// Sorts the callers, and keeps the resolvers in their order. Fails if a
    /// list repeats an entry, or if `system` names a caller of a management
    /// API. `system` has none.
    pub fn new(mut parts: NamespaceParts) -> Result<Self, ShapeError> {
        if parts.namespace.is_system() && !parts.api_callers.is_empty() {
            return Err(ShapeError::SystemApi);
        }
        set::sort(
            &mut parts.api_callers,
            "api_callers",
            Ord::cmp,
            ToString::to_string,
        )?;
        set::sort(
            &mut parts.registry_callers,
            "registry_callers",
            Ord::cmp,
            ToString::to_string,
        )?;
        let mut resolvers = parts.resolvers.clone();
        set::sort(&mut resolvers, "resolvers", Ord::cmp, ToString::to_string)?;
        Ok(Self(parts))
    }

    pub fn parts(&self) -> &NamespaceParts {
        &self.0
    }

    pub fn into_parts(self) -> NamespaceParts {
        self.0
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    /// Reads the file named for `namespace`. It refuses a file that says it is
    /// for another namespace.
    pub fn read(bytes: &[u8], namespace: &name::Namespace) -> Result<Self, ReadError> {
        json::read(
            bytes,
            RELAY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: NamespaceJson| file.into_namespace(namespace),
            Self::json,
        )
    }

    fn json(&self) -> NamespaceJson {
        let parts = &self.0;
        NamespaceJson {
            version: RELAY_VERSION,
            namespace: parts.namespace.to_string(),
            api_callers: parts.api_callers.iter().map(CallerJson::from).collect(),
            registry_callers: parts
                .registry_callers
                .iter()
                .map(CallerJson::from)
                .collect(),
            resolvers: parts.resolvers.clone(),
            pod_connection_limit: parts.pod_connection_limit,
        }
    }
}

/// A port on the host that the relay binds, and where each connection it
/// accepts is carried.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublishedPort {
    pub address: Ipv4Addr,
    pub port: NonZeroU16,
    pub namespace: name::Namespace,
    pub to: PortTarget,
}

/// Where a published port leads. Never to a management API: a port on the
/// host answers every process there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PortTarget {
    /// A listener of a pod of the port's namespace.
    Listener(PodListener),
    /// The namespace's registry, for a program on the host that speaks the
    /// registry's protocol to an address and a port.
    Registry,
}

/// The most the relay carries. Past each it refuses a connection, or, for
/// pipes, falls back to a buffer of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionLimits {
    /// Every connection.
    pub connections: u32,
    /// Tenant pods' connections together.
    pub tenant_connections: u32,
    /// The connections to one published port, off loopback.
    pub published_port_connections: u32,
    /// Pipes holding bytes.
    pub pipes: u32,
}

impl ConnectionLimits {
    /// The limits a relay uses until it has read the machine's file.
    pub const DEFAULT: Self = Self {
        connections: 150_000,
        tenant_connections: 128_000,
        published_port_connections: 4_096,
        pipes: 37_500,
    };
}

/// The limits on a container's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OutputLimits {
    /// The bytes a second a container may print. Past it the relay stops
    /// reading the container's FIFOs until the rate allows.
    pub rate_bytes: u64,
    /// The bytes of a container's output that are kept.
    pub size_bytes: u64,
}

impl OutputLimits {
    /// The limits a relay uses until it has read the machine's file.
    pub const DEFAULT: Self = Self {
        rate_bytes: 1_048_576,
        size_bytes: 10_000_000,
    };
}

/// The machine's file, `machine.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    host_ports: Vec<PublishedPort>,
    connection_limits: ConnectionLimits,
    output_limits: OutputLimits,
}

impl Machine {
    /// The most bytes the machine's file has.
    pub const MAXIMUM_LENGTH: usize = 1024 * 1024;

    /// Sorts the host's ports by address and port. Fails if two have both.
    pub fn new(
        mut host_ports: Vec<PublishedPort>,
        connection_limits: ConnectionLimits,
        output_limits: OutputLimits,
    ) -> Result<Self, ShapeError> {
        set::sort(
            &mut host_ports,
            "host_ports",
            |first, second| (first.address, first.port).cmp(&(second.address, second.port)),
            |port| format!("{}:{}", port.address, port.port),
        )?;
        Ok(Self {
            host_ports,
            connection_limits,
            output_limits,
        })
    }

    pub fn host_ports(&self) -> &[PublishedPort] {
        &self.host_ports
    }

    pub fn connection_limits(&self) -> ConnectionLimits {
        self.connection_limits
    }

    pub fn output_limits(&self) -> OutputLimits {
        self.output_limits
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    pub fn read(bytes: &[u8]) -> Result<Self, ReadError> {
        json::read(
            bytes,
            RELAY_VERSION,
            Self::MAXIMUM_LENGTH,
            MachineJson::into_machine,
            Self::json,
        )
    }

    fn json(&self) -> MachineJson {
        MachineJson {
            version: RELAY_VERSION,
            host_ports: self.host_ports.iter().map(PortJson::from).collect(),
            connection_limits: ConnectionLimitsJson {
                connections: self.connection_limits.connections,
                tenant_connections: self.connection_limits.tenant_connections,
                published_port_connections: self.connection_limits.published_port_connections,
                pipes: self.connection_limits.pipes,
            },
            output_limits: OutputLimitsJson {
                rate_bytes: self.output_limits.rate_bytes,
                size_bytes: self.output_limits.size_bytes,
            },
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ManagerJson {
    Operator,
    Tenant,
}

impl From<Manager> for ManagerJson {
    fn from(manager: Manager) -> Self {
        match manager {
            Manager::Operator => Self::Operator,
            Manager::Tenant => Self::Tenant,
        }
    }
}

impl From<ManagerJson> for Manager {
    fn from(manager: ManagerJson) -> Self {
        match manager {
            ManagerJson::Operator => Self::Operator,
            ManagerJson::Tenant => Self::Tenant,
        }
    }
}

/// Labels as pairs of a key and a value, sorted by key.
type LabelsJson = Vec<(String, String)>;

fn labels_json(labels: &Labels) -> LabelsJson {
    labels
        .as_slice()
        .iter()
        .map(|label| (label.key.clone(), label.value.clone()))
        .collect()
}

fn labels_from(pairs: LabelsJson) -> Result<Labels, ReadError> {
    Labels::new(
        pairs
            .into_iter()
            .map(|(key, value)| Label { key, value })
            .collect(),
    )
    .map_err(refused)
}

/// A caller list's entry: a kind, then `name` or `labels` and never both.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerJson {
    manager: ManagerJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<LabelsJson>,
}

impl From<&Caller> for CallerJson {
    fn from(caller: &Caller) -> Self {
        let (name, labels) = match caller.who() {
            Who::Pod(pod) => (Some(pod.to_string()), None),
            Who::Labels(labels) => (None, Some(labels_json(labels))),
        };
        Self {
            manager: caller.manager().into(),
            name,
            labels,
        }
    }
}

fn callers_from(field: &str, callers: Vec<CallerJson>) -> Result<Vec<Caller>, ReadError> {
    callers
        .into_iter()
        .map(|caller| {
            let manager = caller.manager.into();
            match (caller.name, caller.labels) {
                (Some(pod), None) => Ok(Caller::pod(manager, json::parse(field, &pod)?)),
                (None, Some(labels)) => {
                    Caller::labels(manager, labels_from(labels)?).map_err(refused)
                }
                (Some(_), Some(_)) | (None, None) => Err(refused(format!(
                    "an entry of `{field}` names one pod or a set of labels"
                ))),
            }
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PodJson {
    version: u32,
    run_number: String,
    namespace: String,
    pod: String,
    manager: ManagerJson,
    labels: LabelsJson,
    #[serde(deserialize_with = "crate::json::required")]
    netshim_wire_format: Option<u8>,
    #[serde(deserialize_with = "crate::json::required")]
    egress_proxy: Option<PodListenerJson>,
    listeners: Vec<ListenerJson>,
    upstreams: Vec<UpstreamJson>,
    containers: Vec<String>,
    #[serde(deserialize_with = "crate::json::required")]
    address: Option<Ipv4Addr>,
}

impl PodJson {
    fn into_pod(self, namespace: &name::Namespace, pod: &PodName) -> Result<Pod, ReadError> {
        let number = json::parse("run_number", &self.run_number)?;
        let file_namespace: name::Namespace = json::parse("namespace", &self.namespace)?;
        let file_pod: PodName = json::parse("pod", &self.pod)?;
        if (&file_namespace, &file_pod) != (namespace, pod) {
            return Err(refused(format!(
                "the file is for pod {file_namespace}.{file_pod}, and its name is \
                 for pod {namespace}.{pod}"
            )));
        }
        Pod::new(PodParts {
            run: Run {
                namespace: file_namespace,
                pod: file_pod,
                number,
            },
            manager: self.manager.into(),
            labels: labels_from(self.labels)?,
            netshim: self
                .netshim_wire_format
                .map(|wire_format| Netshim { wire_format }),
            egress_proxy: self
                .egress_proxy
                .map(PodListenerJson::into_listener)
                .transpose()?,
            listeners: self
                .listeners
                .into_iter()
                .map(ListenerJson::into_listener)
                .collect::<Result<_, _>>()?,
            upstreams: self
                .upstreams
                .into_iter()
                .map(UpstreamJson::into_upstream)
                .collect::<Result<_, _>>()?,
            containers: self
                .containers
                .iter()
                .map(|container| json::parse("containers", container))
                .collect::<Result<_, _>>()?,
            address: self.address,
        })
        .map_err(refused)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PodListenerJson {
    pod: String,
    listener: String,
}

impl From<&PodListener> for PodListenerJson {
    fn from(listener: &PodListener) -> Self {
        Self {
            pod: listener.pod.to_string(),
            listener: listener.listener.to_string(),
        }
    }
}

impl PodListenerJson {
    fn into_listener(self) -> Result<PodListener, ReadError> {
        Ok(PodListener {
            pod: json::parse("pod", &self.pod)?,
            listener: json::parse("listener", &self.listener)?,
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FormJson {
    Path,
    Port,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListenerJson {
    name: String,
    form: FormJson,
    callers: Vec<CallerJson>,
}

impl From<&Listener> for ListenerJson {
    fn from(listener: &Listener) -> Self {
        Self {
            name: listener.name.to_string(),
            form: match listener.form {
                ListenerForm::Path => FormJson::Path,
                ListenerForm::Port => FormJson::Port,
            },
            callers: listener.callers.iter().map(CallerJson::from).collect(),
        }
    }
}

impl ListenerJson {
    fn into_listener(self) -> Result<Listener, ReadError> {
        let form = match self.form {
            FormJson::Path => ListenerForm::Path,
            FormJson::Port => ListenerForm::Port,
        };
        let callers = callers_from("callers", self.callers)?;
        Listener::new(json::parse("listeners", &self.name)?, form, callers).map_err(refused)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum NamespaceSocketJson {
    Api,
    Registry,
}

/// An upstream's target: `pod` and `listener`, or `listeners`, or
/// `namespace`, and no other fields.
#[derive(Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "an upstream's target, an object of `pod` and `listener`, `listeners`, or `namespace`"
)]
struct TargetJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    pod: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listener: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listeners: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<NamespaceSocketJson>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpstreamJson {
    name: String,
    to: TargetJson,
}

impl From<&Upstream> for UpstreamJson {
    fn from(upstream: &Upstream) -> Self {
        let none = TargetJson {
            pod: None,
            listener: None,
            listeners: None,
            namespace: None,
        };
        let to = match &upstream.to {
            Target::Listener(listener) => TargetJson {
                pod: Some(listener.pod.to_string()),
                listener: Some(listener.listener.to_string()),
                ..none
            },
            Target::Listeners(listener) => TargetJson {
                listeners: Some(listener.to_string()),
                ..none
            },
            Target::Namespace(socket) => TargetJson {
                namespace: Some(match socket {
                    NamespaceSocket::Api => NamespaceSocketJson::Api,
                    NamespaceSocket::Registry => NamespaceSocketJson::Registry,
                }),
                ..none
            },
        };
        Self {
            name: upstream.name.to_string(),
            to,
        }
    }
}

impl UpstreamJson {
    fn into_upstream(self) -> Result<Upstream, ReadError> {
        let to = match self.to {
            TargetJson {
                pod: Some(pod),
                listener: Some(listener),
                listeners: None,
                namespace: None,
            } => Target::Listener(PodListenerJson { pod, listener }.into_listener()?),
            TargetJson {
                pod: None,
                listener: None,
                listeners: Some(listener),
                namespace: None,
            } => Target::Listeners(json::parse("listeners", &listener)?),
            TargetJson {
                pod: None,
                listener: None,
                listeners: None,
                namespace: Some(socket),
            } => Target::Namespace(match socket {
                NamespaceSocketJson::Api => NamespaceSocket::Api,
                NamespaceSocketJson::Registry => NamespaceSocket::Registry,
            }),
            TargetJson { .. } => {
                return Err(refused(
                    "an upstream leads to one pod's listener, to every listener of a name, or \
                     to one of the namespace's sockets",
                ));
            }
        };
        Ok(Upstream {
            name: json::parse("upstreams", &self.name)?,
            to,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamespaceJson {
    version: u32,
    namespace: String,
    api_callers: Vec<CallerJson>,
    registry_callers: Vec<CallerJson>,
    resolvers: Vec<IpAddr>,
    pod_connection_limit: u32,
}

impl NamespaceJson {
    fn into_namespace(self, namespace: &name::Namespace) -> Result<Namespace, ReadError> {
        let file_namespace: name::Namespace = json::parse("namespace", &self.namespace)?;
        if &file_namespace != namespace {
            return Err(refused(format!(
                "the file is for namespace {file_namespace}, and its name is for \
                 namespace {namespace}"
            )));
        }
        Namespace::new(NamespaceParts {
            namespace: file_namespace,
            api_callers: callers_from("api_callers", self.api_callers)?,
            registry_callers: callers_from("registry_callers", self.registry_callers)?,
            resolvers: self.resolvers,
            pod_connection_limit: self.pod_connection_limit,
        })
        .map_err(refused)
    }
}

/// Where a published port leads: `pod` and `listener`, or `namespace`, and no
/// other fields. It has the shape of an upstream's target.
#[derive(Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a published port's target, an object of `pod` and `listener`, or `namespace`"
)]
struct PortTargetJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    pod: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listener: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<NamespaceSocketJson>,
}

impl From<&PortTarget> for PortTargetJson {
    fn from(target: &PortTarget) -> Self {
        match target {
            PortTarget::Listener(listener) => Self {
                pod: Some(listener.pod.to_string()),
                listener: Some(listener.listener.to_string()),
                namespace: None,
            },
            PortTarget::Registry => Self {
                pod: None,
                listener: None,
                namespace: Some(NamespaceSocketJson::Registry),
            },
        }
    }
}

impl PortTargetJson {
    fn into_target(self) -> Result<PortTarget, ReadError> {
        match self {
            Self {
                pod: Some(pod),
                listener: Some(listener),
                namespace: None,
            } => Ok(PortTarget::Listener(
                PodListenerJson { pod, listener }.into_listener()?,
            )),
            Self {
                pod: None,
                listener: None,
                namespace: Some(NamespaceSocketJson::Registry),
            } => Ok(PortTarget::Registry),
            Self {
                pod: None,
                listener: None,
                namespace: Some(NamespaceSocketJson::Api),
            } => Err(refused(
                "a published port never leads to a namespace's management API",
            )),
            Self { .. } => Err(refused(
                "a published port leads to one pod's listener or to the namespace's registry",
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortJson {
    address: Ipv4Addr,
    port: NonZeroU16,
    namespace: String,
    to: PortTargetJson,
}

impl From<&PublishedPort> for PortJson {
    fn from(port: &PublishedPort) -> Self {
        Self {
            address: port.address,
            port: port.port,
            namespace: port.namespace.to_string(),
            to: PortTargetJson::from(&port.to),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionLimitsJson {
    connections: u32,
    tenant_connections: u32,
    published_port_connections: u32,
    pipes: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputLimitsJson {
    rate_bytes: u64,
    size_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineJson {
    version: u32,
    host_ports: Vec<PortJson>,
    connection_limits: ConnectionLimitsJson,
    output_limits: OutputLimitsJson,
}

impl MachineJson {
    fn into_machine(self) -> Result<Machine, ReadError> {
        let host_ports = self
            .host_ports
            .into_iter()
            .map(|port| {
                Ok(PublishedPort {
                    address: port.address,
                    port: port.port,
                    namespace: json::parse("namespace", &port.namespace)?,
                    to: port.to.into_target()?,
                })
            })
            .collect::<Result<Vec<_>, ReadError>>()?;
        Machine::new(
            host_ports,
            ConnectionLimits {
                connections: self.connection_limits.connections,
                tenant_connections: self.connection_limits.tenant_connections,
                published_port_connections: self.connection_limits.published_port_connections,
                pipes: self.connection_limits.pipes,
            },
            OutputLimits {
                rate_bytes: self.output_limits.rate_bytes,
                size_bytes: self.output_limits.size_bytes,
            },
        )
        .map_err(refused)
    }
}
