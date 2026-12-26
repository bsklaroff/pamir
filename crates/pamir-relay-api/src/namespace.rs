//! Who may open a namespace's own sockets, and what holds for its pods.

use std::net::IpAddr;

use pamir_identifiers as name;

use crate::{
    Caller, ShapeError,
    error::{given, parse},
    pod::callers,
    schema, set,
};

/// The parts of a [`Namespace`], before [`Namespace::new`] checks them. The two
/// caller lists are named fields so that the code that builds the value cannot
/// give one in the other's place: that would grant the registry's callers the
/// management API.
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

/// A namespace, as the relay is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace(NamespaceParts);

impl Namespace {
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
}

impl From<&Namespace> for schema::Namespace {
    fn from(namespace: &Namespace) -> Self {
        let parts = &namespace.0;
        Self {
            namespace: parts.namespace.to_string(),
            api_callers: parts.api_callers.iter().map(Into::into).collect(),
            registry_callers: parts.registry_callers.iter().map(Into::into).collect(),
            resolvers: parts.resolvers.iter().map(ToString::to_string).collect(),
            pod_connection_limit: Some(parts.pod_connection_limit),
        }
    }
}

impl TryFrom<schema::Namespace> for Namespace {
    type Error = ShapeError;

    fn try_from(message: schema::Namespace) -> Result<Self, ShapeError> {
        Self::new(NamespaceParts {
            namespace: parse("namespace", &message.namespace)?,
            api_callers: callers(message.api_callers)?,
            registry_callers: callers(message.registry_callers)?,
            resolvers: message
                .resolvers
                .iter()
                .map(|resolver| parse("resolvers", resolver))
                .collect::<Result<_, _>>()?,
            pod_connection_limit: given("pod_connection_limit", message.pod_connection_limit)?,
        })
    }
}
