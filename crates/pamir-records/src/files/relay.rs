//! The relay's files, worked out from the records: a namespace's file from
//! the namespace's config, the machine's file from the worker's config, and a
//! pod's file from the pod, its live run, and the spec the run started from.
//! Each is a plain function, so the same records give the same bytes, and
//! every file can be written again from them. The control role's
//! `configure` asks the same functions of a config it would store, filled in
//! as a worker is sent it, so a worker never holds a config whose files it
//! cannot write.

use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU16,
};

use pamir_identifiers::{ContainerName, Namespace, PodName, SocketName};
use pamir_netwall::{BlockNumber, PairNumber, Range};
use pamir_state_files::{
    Caller, Label, Labels, Manager, Run, RunNumber,
    relay::{
        self, ConnectionLimits, ListenerForm, NamespaceParts, Netshim, OutputLimits, PodListener,
        PodParts, PortTarget, PublishedPort, Target, Upstream,
    },
};

use super::{FileError, filled, parse};
use crate::shared::{
    NETSHIM,
    schema::{
        self, LabelSet, Manager as RecordManager, NamespaceConfig, Pod, PodRun, PodSpec,
        WorkerConfig, caller, listener, published_port, upstream,
    },
};

/// A namespace's file, from the config the worker holds of it, with every
/// default filled in.
pub fn namespace_file(config: &NamespaceConfig) -> Result<relay::Namespace, FileError> {
    Ok(relay::Namespace::new(NamespaceParts {
        namespace: parse("namespace", &config.namespace)?,
        api_callers: callers(&config.api_callers)?,
        registry_callers: callers(&config.registry_callers)?,
        resolvers: config
            .resolvers
            .iter()
            .map(|resolver| parse::<IpAddr>("resolvers", resolver))
            .collect::<Result<_, _>>()?,
        pod_connection_limit: filled("pod_connection_limit", config.pod_connection_limit)?,
    })?)
}

/// The machine's file, from the worker's config, with every default filled
/// in.
pub fn machine_file(config: &WorkerConfig) -> Result<relay::Machine, FileError> {
    let mut host_ports = Vec::new();
    for port in &config.published_ports {
        let to = match &port.to {
            Some(published_port::To::PodListener(target)) => {
                PortTarget::Listener(pod_listener(target)?)
            }
            Some(published_port::To::Registry(_)) => PortTarget::Registry,
            None => {
                return Err(FileError::Value {
                    field: "published_ports.to",
                    reason: "a published port names no destination".to_owned(),
                });
            }
        };
        host_ports.push(PublishedPort {
            address: parse::<Ipv4Addr>("published_ports.address", &port.address)?,
            port: port_number("published_ports.port", port.port)?,
            namespace: parse::<Namespace>("published_ports.namespace", &port.namespace)?,
            to,
        });
    }
    let relay = config.relay_limits.unwrap_or_default();
    Ok(relay::Machine::new(
        host_ports,
        ConnectionLimits {
            connections: filled("relay_limits.connections", relay.connections)?,
            tenant_connections: filled(
                "relay_limits.tenant_connections",
                relay.tenant_connections,
            )?,
            published_port_connections: filled(
                "relay_limits.published_port_connections",
                relay.published_port_connections,
            )?,
            pipes: filled("relay_limits.pipes", relay.pipes)?,
        },
        OutputLimits {
            rate_bytes: filled("output_bytes_per_second", config.output_bytes_per_second)?,
            size_bytes: filled("output_size_bytes", config.output_size_bytes)?,
        },
    )?)
}

/// A pod's file, from the pod, its live run, the spec the run started from,
/// and the worker's address range, which gives an `internet` pod's address
/// from its pair.
pub fn pod_file(
    pod: &Pod,
    run: &PodRun,
    spec: &PodSpec,
    address_range: &str,
) -> Result<relay::Pod, FileError> {
    let address = match &run.address {
        Some(pair) => {
            let range: Range = parse("address_range", address_range)?;
            let block = u8::try_from(pair.block)
                .ok()
                .and_then(BlockNumber::new)
                .ok_or_else(|| FileError::Value {
                    field: "address.block",
                    reason: format!("{} is no block's number", pair.block),
                })?;
            let number = u8::try_from(pair.pair)
                .ok()
                .and_then(PairNumber::new)
                .ok_or_else(|| FileError::Value {
                    field: "address.pair",
                    reason: format!("{} is no pair's number", pair.pair),
                })?;
            Some(range.pair(block, number).pod)
        }
        None => None,
    };
    let labels = Labels::new(
        spec.labels
            .iter()
            .map(|(key, value)| Label {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
    )?;
    let mut listeners = Vec::new();
    for declared in &spec.listeners {
        let form = match &declared.form {
            Some(listener::Form::Path(_)) => ListenerForm::Path,
            Some(listener::Form::Port(port)) => {
                port_number("listeners.port", *port)?;
                ListenerForm::Port
            }
            None => {
                return Err(FileError::Value {
                    field: "listeners.form",
                    reason: format!("the listener `{}` names no form", declared.name),
                });
            }
        };
        listeners.push(relay::Listener::new(
            parse::<SocketName>("listeners.name", &declared.name)?,
            form,
            callers(&declared.callers)?,
        )?);
    }
    let mut upstreams = Vec::new();
    for declared in &spec.upstreams {
        upstreams.push(Upstream {
            name: parse("upstreams.name", &declared.name)?,
            to: upstream_target(declared)?,
        });
    }
    Ok(relay::Pod::new(PodParts {
        run: Run {
            namespace: parse("namespace", &pod.namespace)?,
            pod: parse::<PodName>("name", &pod.name)?,
            number: RunNumber::new(run.number),
        },
        manager: manager(pod.manager())?,
        labels,
        netshim: run
            .netshim_wire_format
            .map(|format| {
                u8::try_from(format).map_err(|_| FileError::Value {
                    field: "netshim_wire_format",
                    reason: format!("{format} is no wire format's version"),
                })
            })
            .transpose()?
            .map(|wire_format| Netshim { wire_format }),
        egress_proxy: spec.egress_proxy.as_ref().map(pod_listener).transpose()?,
        listeners,
        upstreams,
        containers: run
            .containers
            .iter()
            .filter(|container| container.name != NETSHIM)
            .map(|container| parse::<ContainerName>("containers.name", &container.name))
            .collect::<Result<_, _>>()?,
        address,
    })?)
}

/// A TCP port, from the number a record holds.
fn port_number(field: &'static str, port: u32) -> Result<NonZeroU16, FileError> {
    u16::try_from(port)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or_else(|| FileError::Value {
            field,
            reason: format!("{port} is no port"),
        })
}

/// Where an upstream leads, as the relay's file names it.
fn upstream_target(declared: &schema::Upstream) -> Result<Target, FileError> {
    Ok(match &declared.to {
        Some(upstream::To::PodListener(target)) => Target::Listener(pod_listener(target)?),
        Some(upstream::To::ListenersNamed(name)) => {
            Target::Listeners(parse("upstreams.listeners_named", name)?)
        }
        Some(upstream::To::NamespaceSocket(socket)) => {
            Target::Namespace(match schema::NamespaceSocket::try_from(*socket) {
                Ok(schema::NamespaceSocket::Api) => relay::NamespaceSocket::Api,
                Ok(schema::NamespaceSocket::Registry) => relay::NamespaceSocket::Registry,
                Ok(schema::NamespaceSocket::Unspecified) | Err(_) => {
                    return Err(FileError::Value {
                        field: "upstreams.namespace_socket",
                        reason: format!("{socket} is no namespace's socket"),
                    });
                }
            })
        }
        None => {
            return Err(FileError::Value {
                field: "upstreams.to",
                reason: format!("the upstream `{}` names no destination", declared.name),
            });
        }
    })
}

fn manager(manager: RecordManager) -> Result<Manager, FileError> {
    match manager {
        RecordManager::Operator => Ok(Manager::Operator),
        RecordManager::Tenant => Ok(Manager::Tenant),
        RecordManager::Unspecified => Err(FileError::Value {
            field: "manager",
            reason: "it is not given".to_owned(),
        }),
    }
}

fn pod_listener(target: &schema::PodListener) -> Result<PodListener, FileError> {
    Ok(PodListener {
        pod: parse("pod_listener.pod", &target.pod)?,
        listener: parse("pod_listener.listener", &target.listener)?,
    })
}

/// A caller list, as the relay's files hold it.
fn callers(entries: &[schema::Caller]) -> Result<Vec<Caller>, FileError> {
    entries
        .iter()
        .map(|entry| {
            let manager = manager(entry.manager())?;
            match &entry.who {
                Some(caller::Who::Pod(pod)) => Ok(Caller::pod(manager, parse("callers.pod", pod)?)),
                Some(caller::Who::Labels(LabelSet { labels })) => Ok(Caller::labels(
                    manager,
                    Labels::new(
                        labels
                            .iter()
                            .map(|(key, value)| Label {
                                key: key.clone(),
                                value: value.clone(),
                            })
                            .collect(),
                    )?,
                )?),
                None => Err(FileError::Value {
                    field: "callers.who",
                    reason: "a caller list's entry names no pod".to_owned(),
                }),
            }
        })
        .collect()
}
