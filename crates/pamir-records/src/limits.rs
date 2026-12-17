//! The limits on what a spec and the config may hold. Each repeated field
//! and each field of free text has one, fixed for every namespace. The limits
//! are chosen so that everything worked out from a record fits its own cap
//! by construction: the relay's and the registry's files, each message of
//! the worker API in either direction, and a run's status. The control role
//! checks a spec and the config against them, and text that Pamir writes
//! itself, such as a run's end message, is cut to its limit where it is
//! made. `pamir-worker-api`'s test `the_largest_records_fit` builds the
//! largest records the limits allow, and shows that each output fits.
//!
//! The fields that reach the relay's pod file, of 1 MiB, have the tightest
//! limits: containers, labels, listeners, upstreams, and callers. The fields
//! that reach only a container's exec are held to the kernel's own limits,
//! and the whole spec to [`SPEC_BYTES`]. The text that reaches a file as
//! JSON holds no character that JSON escapes, but for a registry key's line
//! breaks, `"`, and `\`, which JSON writes in two bytes each. So a field takes
//! in the file the bytes its limit counts, and a key twice them at most.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use prost::Message;
use prost_types::Duration;

use crate::{
    control::schema::Namespace,
    shared::schema::{Caller, PodSpec, WorkerConfig, caller},
};

/// The most bytes a spec takes as its caller sent it, encoded. Kubernetes
/// holds an object to about 1.5 MiB.
pub const SPEC_BYTES: usize = 4 * 1024 * 1024;

/// The most containers a pod has, netshim aside.
pub const CONTAINERS: usize = 1024;

/// The most bytes one string of a container's command or arguments takes,
/// or one entry of its environment as `KEY=VALUE`: the kernel's limit on one
/// string that exec takes, `MAX_ARG_STRLEN`.
pub const EXEC_STRING_BYTES: usize = 128 * 1024;

/// The most bytes a container's command, arguments, and environment take
/// together, under the kernel's limit on all that exec takes, which is a
/// quarter of the stack's limit, 2 MiB by default.
pub const EXEC_BYTES: usize = 1024 * 1024;

/// The most bytes a path in a container takes, its working directory or a
/// mount's destination: the kernel's `PATH_MAX`, less its NUL.
pub const PATH_BYTES: usize = 4095;

/// The most mounts a container has.
pub const MOUNTS: usize = 128;

/// The most of a list of short names or modes: a container's added
/// capabilities, and a namespace's runtimes, network modes, and capabilities
/// that its tenant pods may use.
pub const NAMES: usize = 64;

/// The most bytes in a short name that no other rule bounds: the name of a
/// runtime, a capability, an opening, or a namespace's host group.
pub const NAME_BYTES: usize = 63;

/// The most labels a spec has.
pub const LABELS: usize = 256;

/// The most bytes a label's key takes, and a label's value, which hold
/// letters, digits, `-`, `_`, and `.`, as a Kubernetes label's name and
/// value do.
pub const LABEL_BYTES: usize = 63;

/// The most listeners and upstreams a pod has together.
pub const SOCKETS: usize = 512;

/// The most callers a pod's listeners list together, and the most callers a
/// namespace's management API and registry list together.
pub const CALLERS: usize = 1024;

/// The most labels the callers of [`CALLERS`] name together. One caller may
/// name any number of them.
pub const CALLER_LABELS: usize = 3072;

/// The most resolvers a namespace names.
pub const RESOLVERS: usize = 16;

/// The most host path prefixes a namespace names.
pub const HOST_PATH_PREFIXES: usize = 1024;

/// The most keys a namespace's registry takes tokens from.
pub const REGISTRY_KEYS: usize = 32;

/// The most bytes a registry key's id takes, of printable ASCII but `"` and
/// `\`.
pub const REGISTRY_KEY_ID_BYTES: usize = 256;

/// The most bytes a registry key takes, as PEM, of printable ASCII and line
/// breaks: enough for a post-quantum key, ML-DSA-87's of 2,592 bytes, which
/// PEM writes in about 3.6 KB, and for a hybrid of one with a classical key.
pub const REGISTRY_KEY_BYTES: usize = 8192;

/// The most openings the config names.
pub const OPENINGS: usize = 4096;

/// The most destinations the config denies.
pub const DENIED_DESTINATIONS: usize = 4096;

/// The most published ports the config names, each of which the relay's
/// machine file lists, and the relay's answer to it may name with a reason.
pub const PUBLISHED_PORTS: usize = 1024;

/// The highest id a pod has: each of a pod's ids has one in its namespace's
/// block of 65,536 host ids.
pub const POD_ID: u32 = 65_535;

/// The highest id on a host. The one above it means no id.
pub const HOST_ID: u32 = u32::MAX - 1;

/// The most seconds a duration takes, some 10,000 years: protobuf's limit.
pub const DURATION_SECONDS: i64 = 315_576_000_000;

/// The most bytes a run's end message takes. Kubernetes holds a container's
/// termination message to 4 KiB.
pub const END_MESSAGE_BYTES: usize = 4096;

/// A field that holds more than its limit takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastLimit {
    /// The field, as a path, such as `containers[web].mounts`.
    pub field: String,
    /// The reason, as a sentence.
    pub reason: String,
}

impl Display for PastLimit {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}`: {}", self.field, self.reason)
    }
}

impl Error for PastLimit {}

/// Refuses a list of `count` items past `limit`.
fn items(field: impl Display, count: usize, limit: usize) -> Result<(), PastLimit> {
    if count > limit {
        return Err(PastLimit {
            field: field.to_string(),
            reason: format!("it holds {count} items, and at most {limit} are taken"),
        });
    }
    Ok(())
}

/// Refuses text of `length` bytes past `limit`.
fn bytes(field: impl Display, length: usize, limit: usize) -> Result<(), PastLimit> {
    if length > limit {
        return Err(PastLimit {
            field: field.to_string(),
            reason: format!("it is {length} bytes, and at most {limit} are taken"),
        });
    }
    Ok(())
}

/// Refuses a number, such as an id, above `limit`.
pub fn check_number(field: impl Display, number: u32, limit: u32) -> Result<(), PastLimit> {
    if number > limit {
        return Err(PastLimit {
            field: field.to_string(),
            reason: format!("it is {number}, and at most {limit} is taken"),
        });
    }
    Ok(())
}

/// Refuses an amount of 0, where a pod could do nothing with none of it.
pub fn check_above_zero(field: impl Display, amount: Option<u64>) -> Result<(), PastLimit> {
    if amount == Some(0) {
        return Err(PastLimit {
            field: field.to_string(),
            reason: "it is 0, and at least 1 is taken".to_owned(),
        });
    }
    Ok(())
}

/// Refuses a duration below zero, or past [`DURATION_SECONDS`].
pub fn check_duration(field: &str, duration: Option<Duration>) -> Result<(), PastLimit> {
    let Some(Duration { seconds, nanos }) = duration else {
        return Ok(());
    };
    if !(0..=DURATION_SECONDS).contains(&seconds) || !(0..1_000_000_000).contains(&nanos) {
        return Err(PastLimit {
            field: field.to_owned(),
            reason: format!(
                "it is {seconds} s and {nanos} ns, and a duration is from 0 to \
                 {DURATION_SECONDS} s, with fewer than 1,000,000,000 ns"
            ),
        });
    }
    Ok(())
}

/// Refuses a label whose key or value is past [`LABEL_BYTES`], or holds a
/// character other than a letter, a digit, `-`, `_`, or `.`. A key is not
/// empty, and a key and a value that is not empty begin and end with a
/// letter or a digit, as Kubernetes has them.
fn check_label(field: &str, key: &str, value: &str) -> Result<(), PastLimit> {
    bytes(field, key.len(), LABEL_BYTES)?;
    bytes(format!("{field}[{key}]"), value.len(), LABEL_BYTES)?;
    let fits = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            && text
                .bytes()
                .next()
                .is_none_or(|byte| byte.is_ascii_alphanumeric())
            && text
                .bytes()
                .last()
                .is_none_or(|byte| byte.is_ascii_alphanumeric())
    };
    if key.is_empty() || !fits(key) || !fits(value) {
        return Err(PastLimit {
            field: format!("{field}[{key}]"),
            reason: "a label's key and value hold letters, digits, `-`, `_`, and `.`, and \
                     begin and end with a letter or a digit"
                .to_owned(),
        });
    }
    Ok(())
}

/// Refuses callers past [`CALLERS`] together, labels they name past
/// [`CALLER_LABELS`] together, or a label they name that [`check_label`]
/// refuses.
fn check_callers<'callers>(
    field: &str,
    callers: impl Iterator<Item = &'callers Caller>,
) -> Result<(), PastLimit> {
    let mut count = 0;
    let mut labels = 0;
    for caller in callers {
        count += 1;
        if let Some(caller::Who::Labels(set)) = &caller.who {
            labels += set.labels.len();
            for (key, value) in &set.labels {
                check_label(&format!("{field}.labels"), key, value)?;
            }
        }
    }
    items(field, count, CALLERS)?;
    items(format!("{field}.labels"), labels, CALLER_LABELS)
}

/// Holds a spec, as its caller sent it, to the limits.
pub fn check_spec_limits(spec: &PodSpec) -> Result<(), PastLimit> {
    bytes("spec", spec.encoded_len(), SPEC_BYTES)?;
    items("labels", spec.labels.len(), LABELS)?;
    for (key, value) in &spec.labels {
        check_label("labels", key, value)?;
    }
    bytes("runtime", spec.runtime.len(), NAME_BYTES)?;
    items(
        "listeners and upstreams",
        spec.listeners.len() + spec.upstreams.len(),
        SOCKETS,
    )?;
    check_callers(
        "listeners.callers",
        spec.listeners.iter().flat_map(|listener| &listener.callers),
    )?;
    items("containers", spec.containers.len(), CONTAINERS)?;
    for container in &spec.containers {
        let field = |name: &str| format!("containers[{}].{name}", container.name);
        bytes(
            field("working_directory"),
            container.working_directory.len(),
            PATH_BYTES,
        )?;
        let mut exec = 0;
        for (name, text) in container
            .command
            .iter()
            .map(|text| ("command", text.len()))
            .chain(
                container
                    .arguments
                    .iter()
                    .map(|text| ("arguments", text.len())),
            )
            .chain(
                container
                    .environment
                    .iter()
                    .map(|(key, value)| ("environment", key.len() + 1 + value.len())),
            )
        {
            bytes(field(name), text, EXEC_STRING_BYTES)?;
            exec += text;
        }
        bytes(
            field("command, arguments, and environment"),
            exec,
            EXEC_BYTES,
        )?;
        items(field("mounts"), container.mounts.len(), MOUNTS)?;
        for mount in &container.mounts {
            bytes(
                field("mounts.destination"),
                mount.destination.len(),
                PATH_BYTES,
            )?;
        }
        items(
            field("added_capabilities"),
            container.added_capabilities.len(),
            NAMES,
        )?;
        for capability in &container.added_capabilities {
            bytes(field("added_capabilities"), capability.len(), NAME_BYTES)?;
        }
    }
    Ok(())
}

/// Holds a namespace's section of the config to the limits.
pub fn check_namespace_limits(namespace: &Namespace) -> Result<(), PastLimit> {
    let config = namespace.namespace_config.clone().unwrap_or_default();
    check_callers(
        "namespace_config.api_callers and registry_callers",
        config.api_callers.iter().chain(&config.registry_callers),
    )?;
    items(
        "namespace_config.resolvers",
        config.resolvers.len(),
        RESOLVERS,
    )?;
    items(
        "namespace_config.host_path_prefixes",
        config.host_path_prefixes.len(),
        HOST_PATH_PREFIXES,
    )?;
    check_duration(
        "namespace_config.ended_run_retention",
        config.ended_run_retention,
    )?;
    if let Some(user) = &config.workload_user {
        for (field, id, limit) in [
            ("uid", user.uid.unwrap_or_default(), POD_ID),
            ("gid", user.gid.unwrap_or_default(), POD_ID),
            ("host_uid", user.host_uid, HOST_ID),
            ("host_gid", user.host_gid, HOST_ID),
        ] {
            check_number(format!("namespace_config.workload_user.{field}"), id, limit)?;
        }
    }
    bytes("host_group", namespace.host_group.len(), NAME_BYTES)?;
    items(
        "registry_keys",
        namespace.registry_keys.len(),
        REGISTRY_KEYS,
    )?;
    for key in &namespace.registry_keys {
        bytes("registry_keys.id", key.id.len(), REGISTRY_KEY_ID_BYTES)?;
        if !key
            .id
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte) && byte != b'"' && byte != b'\\')
        {
            return Err(PastLimit {
                field: format!("registry_keys[{}].id", key.id),
                reason: "a key's id holds printable ASCII but `\"` and `\\`".to_owned(),
            });
        }
        let field = format!("registry_keys[{}].public_key", key.id);
        bytes(&field, key.public_key.len(), REGISTRY_KEY_BYTES)?;
        if !key
            .public_key
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte) || byte == b'\n')
        {
            return Err(PastLimit {
                field,
                reason: "a key holds printable ASCII and line breaks".to_owned(),
            });
        }
    }
    let limits = namespace.tenant_limits.clone().unwrap_or_default();
    check_above_zero("tenant_limits.memory_bytes", limits.memory_bytes)?;
    for (field, names) in [
        ("tenant_limits.runtimes", &limits.runtimes),
        ("tenant_limits.capabilities", &limits.capabilities),
    ] {
        items(field, names.len(), NAMES)?;
        for name in names {
            bytes(field, name.len(), NAME_BYTES)?;
        }
    }
    items(
        "tenant_limits.network_modes",
        limits.network_modes.len(),
        NAMES,
    )
}

/// Holds the worker's config to the limits.
pub fn check_worker_config_limits(config: &WorkerConfig) -> Result<(), PastLimit> {
    check_above_zero("pod_directory_size_bytes", config.pod_directory_size_bytes)?;
    items("openings", config.openings.len(), OPENINGS)?;
    for opening in &config.openings {
        bytes("openings.name", opening.name.len(), NAME_BYTES)?;
    }
    items(
        "denied_destinations",
        config.denied_destinations.len(),
        DENIED_DESTINATIONS,
    )?;
    items(
        "published_ports",
        config.published_ports.len(),
        PUBLISHED_PORTS,
    )
}

/// `text`, cut to at most `limit` bytes at a character's boundary.
pub fn cut(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}
