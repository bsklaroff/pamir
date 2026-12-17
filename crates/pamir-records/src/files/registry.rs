//! The registry's file of a namespace, worked out from the namespace's
//! section of the config: the keys its tokens are checked against, and what
//! its registry may hold.

use pamir_identifiers::Namespace as NamespaceName;
use pamir_state_files::registry::{self, Key, Limits};

use super::{FileError, parse};
use crate::control::{namespace_name, schema::Namespace};

/// A namespace's registry file, from its section of the config.
pub fn namespace_file(namespace: &Namespace) -> Result<registry::Namespace, FileError> {
    let limits = namespace.registry_limits.unwrap_or_default();
    Ok(registry::Namespace::new(
        parse::<NamespaceName>("namespace", &namespace_name(namespace))?,
        namespace
            .registry_keys
            .iter()
            .map(|key| Key {
                id: key.id.clone(),
                key: key.public_key.clone(),
            })
            .collect(),
        Limits {
            push_bytes: limits.push_bytes,
            repository_bytes: limits.repository_bytes,
            namespace_bytes: limits.namespace_bytes,
        },
    )?)
}
