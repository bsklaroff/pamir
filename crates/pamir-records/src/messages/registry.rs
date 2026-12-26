//! The control role's message to the registry of a namespace, from the
//! namespace's section of the config.

use pamir_identifiers::Namespace as NamespaceName;
use pamir_registry_api::{Key, Limits, Namespace};

use super::{MessageError, parse};
use crate::control::{namespace_name, schema};

/// A namespace's registry: the keys its tokens are checked against, and what
/// it may hold.
pub fn namespace(section: &schema::Namespace) -> Result<Namespace, MessageError> {
    let limits = section.registry_limits.unwrap_or_default();
    Ok(Namespace::new(
        parse::<NamespaceName>("namespace", &namespace_name(section))?,
        section
            .namespace_config
            .as_ref()
            .map(|config| config.id.clone())
            .unwrap_or_default(),
        section
            .registry_keys
            .iter()
            .map(|key| Key {
                id: key.id.clone(),
                public_key: key.public_key.clone(),
            })
            .collect(),
        Limits {
            push_bytes: limits.push_bytes,
            repository_bytes: limits.repository_bytes,
            namespace_bytes: limits.namespace_bytes,
        },
    )?)
}
