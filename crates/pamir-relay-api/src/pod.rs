//! One run of a pod, with all that the relay needs to carry its connections,
//! and no more. It is not the pod's spec, since a spec may hold the pod's
//! environment.

use std::net::Ipv4Addr;

use pamir_identifiers::{ContainerName, NamespaceSocket, PodName, Run, SocketName};

use crate::{
    Caller, Labels, Manager, ShapeError,
    error::{given, parse, run_number},
    label, schema, set,
};

/// A listener of a pod of the same namespace: an egress proxy, the target of an
/// upstream, or where a published port leads.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PodListener {
    pub pod: PodName,
    pub listener: SocketName,
}

impl From<&PodListener> for schema::PodListener {
    fn from(listener: &PodListener) -> Self {
        Self {
            pod: listener.pod.to_string(),
            listener: listener.listener.to_string(),
        }
    }
}

impl TryFrom<schema::PodListener> for PodListener {
    type Error = ShapeError;

    fn try_from(message: schema::PodListener) -> Result<Self, ShapeError> {
        Ok(Self {
            pod: parse("pod_listener.pod", &message.pod)?,
            listener: parse("pod_listener.listener", &message.listener)?,
        })
    }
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

impl From<&Listener> for schema::Listener {
    fn from(listener: &Listener) -> Self {
        Self {
            name: listener.name.to_string(),
            form: match listener.form {
                ListenerForm::Path => schema::ListenerForm::Path,
                ListenerForm::Port => schema::ListenerForm::Port,
            }
            .into(),
            callers: listener.callers.iter().map(Into::into).collect(),
        }
    }
}

impl TryFrom<schema::Listener> for Listener {
    type Error = ShapeError;

    fn try_from(message: schema::Listener) -> Result<Self, ShapeError> {
        let form = match message.form() {
            schema::ListenerForm::Path => ListenerForm::Path,
            schema::ListenerForm::Port => ListenerForm::Port,
            schema::ListenerForm::Unspecified => {
                return Err(ShapeError::Missing {
                    field: "listeners.form",
                });
            }
        };
        Self::new(
            parse("listeners.name", &message.name)?,
            form,
            callers(message.callers)?,
        )
    }
}

/// Reads a caller list.
pub(crate) fn callers(messages: Vec<schema::Caller>) -> Result<Vec<Caller>, ShapeError> {
    messages.into_iter().map(Caller::try_from).collect()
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

impl From<&Upstream> for schema::Upstream {
    fn from(upstream: &Upstream) -> Self {
        Self {
            name: upstream.name.to_string(),
            to: Some(match &upstream.to {
                Target::Listener(listener) => schema::upstream::To::PodListener(listener.into()),
                Target::Listeners(name) => schema::upstream::To::ListenersNamed(name.to_string()),
                Target::Namespace(socket) => schema::upstream::To::NamespaceSocket(
                    match socket {
                        NamespaceSocket::Api => schema::NamespaceSocket::Api,
                        NamespaceSocket::Registry => schema::NamespaceSocket::Registry,
                    }
                    .into(),
                ),
            }),
        }
    }
}

impl TryFrom<schema::Upstream> for Upstream {
    type Error = ShapeError;

    fn try_from(message: schema::Upstream) -> Result<Self, ShapeError> {
        let to = match given("upstreams.to", message.to)? {
            schema::upstream::To::PodListener(listener) => Target::Listener(listener.try_into()?),
            schema::upstream::To::ListenersNamed(name) => {
                Target::Listeners(parse("upstreams.listeners_named", &name)?)
            }
            schema::upstream::To::NamespaceSocket(socket) => {
                Target::Namespace(match schema::NamespaceSocket::try_from(socket) {
                    Ok(schema::NamespaceSocket::Api) => NamespaceSocket::Api,
                    Ok(schema::NamespaceSocket::Registry) => NamespaceSocket::Registry,
                    Ok(schema::NamespaceSocket::Unspecified) | Err(_) => {
                        return Err(ShapeError::Missing {
                            field: "upstreams.namespace_socket",
                        });
                    }
                })
            }
        };
        Ok(Self {
            name: parse("upstreams.name", &message.name)?,
            to,
        })
    }
}

/// The parts of a [`Pod`], before [`Pod::new`] checks them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodParts {
    /// The pod's namespace, its name, and its run number. The run's socket
    /// directory, its FIFOs, and its output are each named by it.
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

/// A pod, as the relay is told of it. Every [`Pod`] has passed [`Pod::new`]'s
/// checks, so the relay can carry for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pod(PodParts);

impl Pod {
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
}

impl From<&Pod> for schema::Pod {
    fn from(pod: &Pod) -> Self {
        let parts = &pod.0;
        Self {
            namespace: parts.run.namespace.to_string(),
            name: parts.run.pod.to_string(),
            run_number: parts.run.number.number(),
            manager: schema::Manager::from(parts.manager).into(),
            labels: (&parts.labels).into(),
            netshim_wire_format: parts.netshim.map(|netshim| netshim.wire_format.into()),
            egress_proxy: parts.egress_proxy.as_ref().map(Into::into),
            listeners: parts.listeners.iter().map(Into::into).collect(),
            upstreams: parts.upstreams.iter().map(Into::into).collect(),
            containers: parts.containers.iter().map(ToString::to_string).collect(),
            address: parts.address.map(|address| address.to_string()),
        }
    }
}

/// A message that is refused still names its run by `run_number`, so the relay
/// answers that run as failed.
impl TryFrom<schema::Pod> for Pod {
    type Error = ShapeError;

    fn try_from(message: schema::Pod) -> Result<Self, ShapeError> {
        let manager = label::manager(message.manager())?;
        Self::new(PodParts {
            run: Run {
                namespace: parse("namespace", &message.namespace)?,
                pod: parse("name", &message.name)?,
                number: run_number(message.run_number)?,
            },
            manager,
            labels: message.labels.into(),
            netshim: message
                .netshim_wire_format
                .map(|format| {
                    u8::try_from(format)
                        .map(|wire_format| Netshim { wire_format })
                        .map_err(|error| ShapeError::Value {
                            field: "netshim_wire_format",
                            text: format.to_string(),
                            reason: error.to_string(),
                        })
                })
                .transpose()?,
            egress_proxy: message.egress_proxy.map(TryInto::try_into).transpose()?,
            listeners: message
                .listeners
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            upstreams: message
                .upstreams
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            containers: message
                .containers
                .iter()
                .map(|container| parse("containers", container))
                .collect::<Result<_, _>>()?,
            address: message
                .address
                .map(|address| parse("address", &address))
                .transpose()?,
        })
    }
}
