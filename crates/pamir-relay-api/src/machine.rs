//! The host's published ports, and the relay's limits.

use std::{net::Ipv4Addr, num::NonZeroU16};

use pamir_identifiers as name;

use crate::{
    PodListener, ShapeError,
    error::{self, given, parse},
    schema, set,
};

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

impl From<&PublishedPort> for schema::PublishedPort {
    fn from(port: &PublishedPort) -> Self {
        Self {
            address: port.address.to_string(),
            port: port.port.get().into(),
            namespace: port.namespace.to_string(),
            to: Some(match &port.to {
                PortTarget::Listener(listener) => {
                    schema::published_port::To::PodListener(listener.into())
                }
                PortTarget::Registry => {
                    schema::published_port::To::Registry(schema::NamespaceRegistry {})
                }
            }),
        }
    }
}

impl TryFrom<schema::PublishedPort> for PublishedPort {
    type Error = ShapeError;

    fn try_from(message: schema::PublishedPort) -> Result<Self, ShapeError> {
        Ok(Self {
            address: parse("published_ports.address", &message.address)?,
            port: error::port(message.port).ok_or_else(|| ShapeError::Value {
                field: "published_ports.port",
                text: message.port.to_string(),
                reason: "a port is from 1 to 65535".to_owned(),
            })?,
            namespace: parse("published_ports.namespace", &message.namespace)?,
            to: match given("published_ports.to", message.to)? {
                schema::published_port::To::PodListener(listener) => {
                    PortTarget::Listener(listener.try_into()?)
                }
                schema::published_port::To::Registry(_) => PortTarget::Registry,
            },
        })
    }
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
    /// The limits where the config gives none, and those a relay uses where it
    /// refuses the machine it was told.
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
    /// The limits where the config gives none, and those a relay uses where it
    /// refuses the machine it was told.
    pub const DEFAULT: Self = Self {
        rate_bytes: 1_048_576,
        size_bytes: 10_000_000,
    };
}

/// The machine, as the relay is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    generation: u64,
    published_ports: Vec<PublishedPort>,
    connection_limits: ConnectionLimits,
    output_limits: OutputLimits,
}

impl Machine {
    /// Sorts the ports by address and port. Fails if two have both.
    pub fn new(
        generation: u64,
        mut published_ports: Vec<PublishedPort>,
        connection_limits: ConnectionLimits,
        output_limits: OutputLimits,
    ) -> Result<Self, ShapeError> {
        set::sort(
            &mut published_ports,
            "published_ports",
            |first, second| (first.address, first.port).cmp(&(second.address, second.port)),
            |port| format!("{}:{}", port.address, port.port),
        )?;
        Ok(Self {
            generation,
            published_ports,
            connection_limits,
            output_limits,
        })
    }

    /// The generation of the config this was worked out from. One generation
    /// has one set of published ports. A limit the config leaves unset takes
    /// the default of the build that sent it.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn published_ports(&self) -> &[PublishedPort] {
        &self.published_ports
    }

    /// Whether the machine publishes this port.
    pub(crate) fn publishes(&self, address: Ipv4Addr, port: NonZeroU16) -> bool {
        self.published_ports
            .binary_search_by(|published| (published.address, published.port).cmp(&(address, port)))
            .is_ok()
    }

    pub fn connection_limits(&self) -> ConnectionLimits {
        self.connection_limits
    }

    pub fn output_limits(&self) -> OutputLimits {
        self.output_limits
    }
}

impl From<&Machine> for schema::Machine {
    fn from(machine: &Machine) -> Self {
        let connections = machine.connection_limits;
        let output = machine.output_limits;
        Self {
            generation: machine.generation,
            published_ports: machine.published_ports.iter().map(Into::into).collect(),
            connection_limits: Some(schema::ConnectionLimits {
                connections: Some(connections.connections),
                tenant_connections: Some(connections.tenant_connections),
                published_port_connections: Some(connections.published_port_connections),
                pipes: Some(connections.pipes),
            }),
            output_limits: Some(schema::OutputLimits {
                rate_bytes: Some(output.rate_bytes),
                size_bytes: Some(output.size_bytes),
            }),
        }
    }
}

impl TryFrom<schema::Machine> for Machine {
    type Error = ShapeError;

    fn try_from(message: schema::Machine) -> Result<Self, ShapeError> {
        let connections = given("connection_limits", message.connection_limits)?;
        let output = given("output_limits", message.output_limits)?;
        Self::new(
            message.generation,
            message
                .published_ports
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            ConnectionLimits {
                connections: given("connection_limits.connections", connections.connections)?,
                tenant_connections: given(
                    "connection_limits.tenant_connections",
                    connections.tenant_connections,
                )?,
                published_port_connections: given(
                    "connection_limits.published_port_connections",
                    connections.published_port_connections,
                )?,
                pipes: given("connection_limits.pipes", connections.pipes)?,
            },
            OutputLimits {
                rate_bytes: given("output_limits.rate_bytes", output.rate_bytes)?,
                size_bytes: given("output_limits.size_bytes", output.size_bytes)?,
            },
        )
    }
}
