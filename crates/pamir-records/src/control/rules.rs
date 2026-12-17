//! The control role's plain functions of its records: a spec held to its
//! namespace's limits, the defaults filled into what a worker is sent, what a
//! worker should have, a pod's phase, and the next pod whose time is up.

use std::{
    collections::BTreeSet,
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_identifiers::{ContainerName, HostPath};
use pamir_state_files::relay::{ConnectionLimits, OutputLimits};
use prost_types::{Duration, Timestamp};

use super::{
    ControlState,
    schema::{Namespace, TenantLimits},
};
use crate::limits::{
    HOST_ID, POD_ID, PastLimit, check_above_zero, check_duration, check_number, check_spec_limits,
};
use crate::shared::{
    PodKey, compare_times, later,
    schema::{
        DesiredState, FileLimit, Manager, MountPropagation, NamespaceConfig, NetworkMode, Pod,
        PodResources, PodRunState, PodSpec, PodStatus, RelayLimits, RestartPolicy, SocketFile,
        WorkerConfig, mount,
    },
};

/// The time a container has to exit after SIGTERM, where its spec gives none.
const STOP_GRACE_PERIOD: Duration = Duration {
    seconds: 10,
    nanos: 0,
};

/// A container's limit on open files, where its spec gives none.
const FILE_LIMIT: FileLimit = FileLimit {
    soft: 1_024,
    hard: 524_288,
};

/// The most connections the relay carries for one tenant pod, where the
/// namespace gives none.
const POD_CONNECTION_LIMIT: u32 = 1_024;

/// How long an ended run is kept, where the namespace gives no time.
const ENDED_RUN_RETENTION: Duration = Duration {
    seconds: 60 * 60,
    nanos: 0,
};

/// The free space the image store keeps, where the config gives none.
const STORE_RESERVE_BYTES: u64 = 5_000_000_000;

/// The size of a pod's `/run/pod`, where the config gives none.
const POD_DIRECTORY_SIZE_BYTES: u64 = 16 * 1_024 * 1_024;

/// netshim's cap on names, where the config gives none.
const LOOKUP_NAME_LIMIT: u32 = 131_072;

/// The path of a pod's shared directory in each container that mounts it.
const POD_DIRECTORY: &str = "/run/pod";

/// An upstream's socket files where its spec gives no owner and mode: only
/// the pod's root opens them.
const SOCKET_FILE_MODE: u32 = 0o600;

/// The runtime handler of gVisor, whose root size limit is its own.
const GVISOR: &str = "runsc";

/// A field of a spec that the control role refuses, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecRefusal {
    /// The field, as a path, such as `containers[web].privileged`.
    pub field: String,
    /// The reason, as a sentence.
    pub reason: String,
}

impl Display for SpecRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}`: {}", self.field, self.reason)
    }
}

impl Error for SpecRefusal {}

impl From<PastLimit> for SpecRefusal {
    fn from(past: PastLimit) -> SpecRefusal {
        SpecRefusal {
            field: past.field,
            reason: past.reason,
        }
    }
}

fn refuse(field: impl Into<String>, reason: impl Into<String>) -> Result<(), SpecRefusal> {
    Err(SpecRefusal {
        field: field.into(),
        reason: reason.into(),
    })
}

/// Whether `image` is the digest of an image, as `sha256:` and 64 lowercase
/// hexadecimal digits.
fn is_digest(image: &str) -> bool {
    image.strip_prefix("sha256:").is_some_and(|digits| {
        digits.len() == 64
            && digits
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Refuses a path in a container that is not absolute, or that a second
/// spelling could name, so that two mounts at one path are told.
fn check_path(field: String, path: &str) -> Result<(), SpecRefusal> {
    if HostPath::from_str(path).is_err() {
        refuse(
            field,
            format!(
                "`{path}` is not an absolute path with no part that is empty, `.`, or `..`, and \
                 no NUL"
            ),
        )?;
    }
    Ok(())
}

/// Refuses a spec that sets a field Pamir sets.
pub fn check_unset_by_caller(spec: &PodSpec) -> Result<(), SpecRefusal> {
    if !spec.id.is_empty() {
        refuse("id", "Pamir sets it")?;
    }
    if !spec.pod_id.is_empty() {
        refuse("pod_id", "Pamir sets it")?;
    }
    Ok(())
}

/// Holds a spec, as its caller sent it, to the rules every spec keeps and, for
/// a tenant pod, to its namespace's limits. The relay's pod file refuses the
/// rest: two containers of one name, and the listeners and upstreams, their
/// names, and where each leads. The control role builds that file of a spec
/// it accepts, since the file is the one definition of what the relay can
/// carry. A container's name is parsed here too, since the file leaves out a
/// container of netshim's name.
pub fn check_spec(
    spec: &PodSpec,
    manager: Manager,
    namespace: &Namespace,
) -> Result<(), SpecRefusal> {
    check_unset_by_caller(spec)?;
    check_spec_limits(spec)?;
    if spec.restart() == RestartPolicy::Unspecified {
        refuse("restart", "a spec must set it")?;
    }
    if spec.auto_remove && spec.restart() == RestartPolicy::Always {
        refuse(
            "auto_remove",
            "a pod whose `restart` is always has no end at which to remove it",
        )?;
    }
    if manager == Manager::Unspecified {
        refuse("manager", "Pamir sets it, and it is not set")?;
    }
    if spec.containers.is_empty() {
        refuse("containers", "a pod has at least one container")?;
    }
    check_duration("stop_grace_period", spec.stop_grace_period)?;
    if let Some(resources) = &spec.resources {
        check_above_zero("resources.memory_limit_bytes", resources.memory_limit_bytes)?;
        check_above_zero("resources.process_limit", resources.process_limit)?;
    }
    if NetworkMode::try_from(spec.network).is_err() {
        refuse("network", format!("{} is no network mode", spec.network))?;
    }
    if spec.runtime.is_empty() {
        refuse("runtime", "a spec must set it")?;
    }
    // A pod that runs as the host's users maps no ids, so it may use any.
    let highest_id = if spec.host_users { HOST_ID } else { POD_ID };
    for upstream in &spec.upstreams {
        if let Some(file) = &upstream.file {
            let field = |name: &str| format!("upstreams[{}].file.{name}", upstream.name);
            check_number(field("uid"), file.uid, highest_id)?;
            check_number(field("gid"), file.gid, highest_id)?;
            if file.mode == Some(0) {
                refuse(field("mode"), "a mode of 0 lets no user but root connect")?;
            }
            if let Some(mode) = file.mode.filter(|mode| *mode > 0o777) {
                refuse(
                    field("mode"),
                    format!("{mode:o} has more than the permission bits, 777"),
                )?;
            }
        }
    }
    for container in &spec.containers {
        // An empty working directory is the image's.
        if !container.working_directory.is_empty() {
            check_path(
                format!("containers[{}].working_directory", container.name),
                &container.working_directory,
            )?;
        }
        let mut destinations = BTreeSet::new();
        for mount in &container.mounts {
            check_path(
                format!("containers[{}].mounts.destination", container.name),
                &mount.destination,
            )?;
            if !destinations.insert(mount.destination.as_str()) {
                refuse(
                    format!("containers[{}].mounts.destination", container.name),
                    format!("two mounts are at `{}`", mount.destination),
                )?;
            }
            if container.mounts_pod_directory && mount.destination == POD_DIRECTORY {
                refuse(
                    format!("containers[{}].mounts.destination", container.name),
                    format!(
                        "`mounts_pod_directory` already mounts the pod's directory at \
                         `{POD_DIRECTORY}`"
                    ),
                )?;
            }
            match &mount.source {
                Some(mount::Source::HostPath(host_path)) => {
                    if let Err(error) = HostPath::from_str(&host_path.path) {
                        refuse(
                            format!("containers[{}].mounts.host_path.path", container.name),
                            format!("`{}`: {error}", host_path.path),
                        )?;
                    }
                    if MountPropagation::try_from(host_path.propagation).is_err() {
                        refuse(
                            format!(
                                "containers[{}].mounts.host_path.propagation",
                                container.name
                            ),
                            format!("{} is no propagation", host_path.propagation),
                        )?;
                    }
                    // A mount made in the pod reaches the host only from the
                    // host's own kernel, with no user mapping, and with the
                    // privilege to mount.
                    if host_path.propagation() == MountPropagation::Both
                        && !(spec.host_users && container.privileged && spec.runtime != GVISOR)
                    {
                        refuse(
                            format!(
                                "containers[{}].mounts.host_path.propagation",
                                container.name
                            ),
                            "both ways takes a privileged container, in a pod that sets \
                             `host_users` and does not run under gVisor",
                        )?;
                    }
                }
                Some(mount::Source::Scratch(scratch)) => {
                    check_above_zero(
                        format!("containers[{}].mounts.scratch.size_bytes", container.name),
                        Some(scratch.size_bytes),
                    )?;
                }
                None => refuse(
                    format!("containers[{}].mounts.source", container.name),
                    "a mount must name its source",
                )?,
            }
        }
        if let Err(error) = ContainerName::from_str(&container.name) {
            refuse(
                format!("containers[{}].name", container.name),
                error.to_string(),
            )?;
        }
        if !is_digest(&container.image) {
            refuse(
                format!("containers[{}].image", container.name),
                format!(
                    "`{}` is not a digest, `sha256:` and 64 lowercase hexadecimal digits",
                    container.image
                ),
            )?;
        }
        if let Some(user) = &container.user {
            let field = |name: &str| format!("containers[{}].user.{name}", container.name);
            for (name, id) in [("uid", user.uid), ("gid", user.gid)] {
                match id {
                    Some(id) => check_number(field(name), id, highest_id)?,
                    None => refuse(field(name), "a spec must set it, since an id of 0 is root")?,
                }
            }
        }
        if let Some(limit) = &container.file_limit {
            let field = format!("containers[{}].file_limit", container.name);
            check_above_zero(format!("{field}.soft"), Some(limit.soft))?;
            if limit.soft > limit.hard {
                refuse(
                    field,
                    format!(
                        "its soft limit, {}, is above its hard limit, {}",
                        limit.soft, limit.hard
                    ),
                )?;
            }
        }
        // Exec ends each string at a NUL, and a variable's name at its first
        // `=`.
        if container
            .command
            .iter()
            .chain(&container.arguments)
            .chain(container.environment.keys())
            .chain(container.environment.values())
            .any(|text| text.contains('\0'))
        {
            refuse(
                format!(
                    "containers[{}].command, arguments, and environment",
                    container.name
                ),
                "a string of them holds a NUL",
            )?;
        }
        if let Some(name) = container
            .environment
            .keys()
            .find(|name| name.is_empty() || name.contains('='))
        {
            refuse(
                format!("containers[{}].environment", container.name),
                format!("`{name}` is not a variable's name, which is not empty and holds no `=`"),
            )?;
        }
    }
    match manager {
        Manager::Operator => Ok(()),
        Manager::Tenant | Manager::Unspecified => check_tenant(spec, namespace),
    }
}

/// Holds a tenant pod's spec to its namespace's limits.
fn check_tenant(spec: &PodSpec, namespace: &Namespace) -> Result<(), SpecRefusal> {
    let operator_only = "only an operator pod may set it";
    let limits = namespace.tenant_limits.clone().unwrap_or_default();
    let config = namespace.namespace_config.clone().unwrap_or_default();
    if spec.host_users {
        refuse("host_users", operator_only)?;
    }
    if spec.host_pid {
        refuse("host_pid", operator_only)?;
    }
    if !limits.runtimes.contains(&spec.runtime) {
        refuse("runtime", "the namespace's limits do not allow it")?;
    }
    let network = filled_network(spec.network());
    if !limits.network_modes.contains(&i32::from(network)) {
        refuse("network", "the namespace's limits do not allow it")?;
    }
    let resources = spec.resources.unwrap_or_default();
    at_most(
        "resources.memory_limit_bytes",
        resources.memory_limit_bytes,
        limits.memory_bytes,
    )?;
    at_most(
        "resources.swap_limit_bytes",
        resources.swap_limit_bytes,
        limits.swap_bytes,
    )?;
    for container in &spec.containers {
        let field = |name: &str| format!("containers[{}].{name}", container.name);
        if container.privileged {
            refuse(field("privileged"), operator_only)?;
        }
        if container.seccomp_unconfined {
            refuse(field("seccomp_unconfined"), operator_only)?;
        }
        if container.allow_privilege_escalation {
            refuse(field("allow_privilege_escalation"), operator_only)?;
        }
        for capability in &container.added_capabilities {
            if !limits.capabilities.contains(capability) {
                refuse(
                    field("added_capabilities"),
                    format!("the namespace's limits do not allow `{capability}`"),
                )?;
            }
        }
        // A root size of 0 is no limit, as the pod's request and as the
        // namespace's limit.
        if let Some(limit) = root_size_limit(&limits, &spec.runtime).filter(|limit| *limit != 0) {
            if container.root_size_bytes == Some(0) {
                refuse(
                    field("root_size_bytes"),
                    format!("0 is no limit, and the namespace's limit is {limit}"),
                )?;
            }
            at_most(
                &field("root_size_bytes"),
                container.root_size_bytes,
                Some(limit),
            )?;
        }
        for mount in &container.mounts {
            match &mount.source {
                Some(mount::Source::HostPath(host_path)) => {
                    // `check_spec` refused a path that is not a host path, and
                    // `configure` a prefix.
                    let path = HostPath::from_str(&host_path.path).ok();
                    let under = |prefix: &String| {
                        HostPath::from_str(prefix).is_ok_and(|prefix| {
                            path.as_ref().is_some_and(|path| path.starts_with(&prefix))
                        })
                    };
                    if !config.host_path_prefixes.iter().any(under) {
                        refuse(
                            field("mounts.host_path.path"),
                            format!(
                                "`{}` is under none of the namespace's host path prefixes",
                                host_path.path
                            ),
                        )?;
                    }
                }
                Some(mount::Source::Scratch(scratch)) => at_most(
                    &field("mounts.scratch.size_bytes"),
                    Some(scratch.size_bytes),
                    limits.scratch_size_bytes,
                )?,
                None => {}
            }
        }
    }
    Ok(())
}

/// Refuses `value` where it is past `limit`. An unset limit is no limit.
fn at_most(field: &str, value: Option<u64>, limit: Option<u64>) -> Result<(), SpecRefusal> {
    if let (Some(value), Some(limit)) = (value, limit)
        && value > limit
    {
        return refuse(
            field,
            format!("{value} is past the namespace's limit of {limit}"),
        );
    }
    Ok(())
}

/// The namespace's largest root filesystem of a container under `runtime`.
fn root_size_limit(limits: &TenantLimits, runtime: &str) -> Option<u64> {
    if runtime == GVISOR {
        limits.gvisor_root_size_bytes
    } else {
        limits.runc_root_size_bytes
    }
}

fn filled_network(network: NetworkMode) -> NetworkMode {
    match network {
        NetworkMode::Unspecified => NetworkMode::None,
        NetworkMode::None | NetworkMode::Internet => network,
    }
}

/// A spec with every default filled in, as a worker is sent it: the network,
/// the time to exit after SIGTERM, the namespace's limits on memory, swap, and
/// the size of a root filesystem, each container's limit on open files, and the
/// owner and mode of each upstream's socket files.
pub fn fill_spec(spec: &PodSpec, namespace: &Namespace) -> PodSpec {
    let limits = namespace.tenant_limits.clone().unwrap_or_default();
    let mut filled = spec.clone();
    filled.set_network(filled_network(spec.network()));
    filled.stop_grace_period = Some(spec.stop_grace_period.unwrap_or(STOP_GRACE_PERIOD));
    let resources = filled.resources.get_or_insert_with(PodResources::default);
    resources.memory_limit_bytes = resources.memory_limit_bytes.or(limits.memory_bytes);
    resources.swap_limit_bytes = resources.swap_limit_bytes.or(limits.swap_bytes);
    for upstream in &mut filled.upstreams {
        let file = upstream.file.get_or_insert_with(SocketFile::default);
        file.mode.get_or_insert(SOCKET_FILE_MODE);
    }
    let root_size = root_size_limit(&limits, &spec.runtime);
    for container in &mut filled.containers {
        container.root_size_bytes = container.root_size_bytes.or(root_size);
        if container.file_limit.is_none() {
            container.file_limit = Some(FILE_LIMIT);
        }
        for mount in &mut container.mounts {
            if let Some(mount::Source::HostPath(host_path)) = &mut mount.source
                && host_path.propagation() == MountPropagation::Unspecified
            {
                host_path.set_propagation(MountPropagation::None);
            }
        }
    }
    filled
}

/// A namespace's config with every default filled in, as a worker is sent
/// it.
pub fn fill_namespace_config(config: &NamespaceConfig) -> NamespaceConfig {
    let mut filled = config.clone();
    filled.pod_connection_limit = Some(config.pod_connection_limit.unwrap_or(POD_CONNECTION_LIMIT));
    filled.ended_run_retention = Some(config.ended_run_retention.unwrap_or(ENDED_RUN_RETENTION));
    filled
}

/// The worker's config with every default filled in, as a worker is sent it.
pub fn fill_worker_config(config: &WorkerConfig) -> WorkerConfig {
    let connections = ConnectionLimits::DEFAULT;
    let output = OutputLimits::DEFAULT;
    let relay = config.relay_limits.unwrap_or_default();
    let mut filled = config.clone();
    filled.relay_limits = Some(RelayLimits {
        connections: Some(relay.connections.unwrap_or(connections.connections)),
        tenant_connections: Some(
            relay
                .tenant_connections
                .unwrap_or(connections.tenant_connections),
        ),
        published_port_connections: Some(
            relay
                .published_port_connections
                .unwrap_or(connections.published_port_connections),
        ),
        pipes: Some(relay.pipes.unwrap_or(connections.pipes)),
    });
    filled.output_bytes_per_second =
        Some(config.output_bytes_per_second.unwrap_or(output.rate_bytes));
    filled.output_size_bytes = Some(config.output_size_bytes.unwrap_or(output.size_bytes));
    filled.store_reserve_bytes = Some(config.store_reserve_bytes.unwrap_or(STORE_RESERVE_BYTES));
    filled.pod_directory_size_bytes = Some(
        config
            .pod_directory_size_bytes
            .unwrap_or(POD_DIRECTORY_SIZE_BYTES),
    );
    filled.lookup_name_limit = Some(config.lookup_name_limit.unwrap_or(LOOKUP_NAME_LIMIT));
    filled
}

/// A pod a worker should have, with its filled-in spec where the worker's
/// last status names another.
#[derive(Clone, Debug, PartialEq)]
pub struct Desired {
    pub pod: Pod,
    pub spec: Option<PodSpec>,
}

/// Every pod the worker should have, in the order of their keys: each pod that
/// is not being removed. A pod's filled-in spec goes with it where the worker
/// has not reported holding it: a new pod, a new spec, or a pod that the
/// worker lost and is to make again.
pub fn desired_pods(state: &ControlState) -> Vec<Desired> {
    state
        .pods()
        .values()
        .filter_map(|pod| desired_pod(state, &pod.id))
        .collect()
}

/// Whether a pod is being removed: it is to be gone, and its worker has not
/// said that it is.
pub(super) fn is_removing(pod: &Pod) -> bool {
    pod.desired_state() == DesiredState::Removed
}

/// The pod with the id `pod_id` as its worker should have it, unless it is
/// being removed.
pub fn desired_pod(state: &ControlState, pod_id: &str) -> Option<Desired> {
    let pod = state.pod_by_id(pod_id).filter(|pod| !is_removing(pod))?;
    let spec = if state
        .status(pod_id)
        .is_some_and(|status| status.spec_id == pod.spec_id)
    {
        None
    } else {
        state.spec(&pod.spec_id).cloned()
    };
    Some(Desired {
        pod: pod.clone(),
        spec,
    })
}

/// The ids of the pods that are being removed. A full sync asks the worker
/// again for each removal, since an answer may have been lost with the stream
/// before.
pub fn removing_pods(state: &ControlState) -> impl Iterator<Item = &str> {
    state
        .pods()
        .values()
        .filter(|pod| is_removing(pod))
        .map(|pod| pod.id.as_str())
}

/// How a pod is, as a caller reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Its run has not yet started all of its containers, or its worker has
    /// not yet reported a run of its last start or restart.
    Starting,
    /// All of its caller's containers are running.
    Running,
    /// Its run ended, and Pamir starts it again after a wait.
    Waiting,
    /// It was stopped, and stays a pod.
    Stopped,
    /// It is over: its run ended, and it is not started again.
    Ended,
    /// It is being removed: its worker has not yet said that it is gone.
    Removing,
}

/// The phase of `pod`, from its spec's restart policy and its last status. What
/// callers asked of the pod decides only whether the worker has answered: a
/// pod whose last start or restart the worker has not taken is starting.
/// Everything else is as the worker last said it.
pub fn phase(pod: &Pod, restart: RestartPolicy, status: Option<&PodStatus>) -> Phase {
    if is_removing(pod) {
        return Phase::Removing;
    }
    let Some(status) = status else {
        return Phase::Starting;
    };
    if status.generation < pod.generation {
        return Phase::Starting;
    }
    let stopped = status.desired_state() == DesiredState::Stopped;
    let Some(run) = &status.run else {
        return match (stopped, restart) {
            (false, _) => Phase::Starting,
            (true, RestartPolicy::Always) => Phase::Stopped,
            (true, RestartPolicy::Never | RestartPolicy::Unspecified) => Phase::Ended,
        };
    };
    // The worker is still ending the run that the restart replaced.
    if !stopped && run.generation < status.generation {
        return Phase::Starting;
    }
    match run.state() {
        PodRunState::Starting | PodRunState::Unspecified => Phase::Starting,
        PodRunState::Running => Phase::Running,
        PodRunState::Ended => match (restart, stopped) {
            (RestartPolicy::Always, false) => Phase::Waiting,
            (RestartPolicy::Always, true) => Phase::Stopped,
            (RestartPolicy::Never | RestartPolicy::Unspecified, _) => Phase::Ended,
        },
    }
}

/// The time a pod that does not restart by itself ended, by `status`, where it
/// did: its worker holds the pod's generation, and either the run of that
/// generation has ended, or the pod was stopped before the worker began one.
/// A pod stopped so ended with the run before, or, where it has had none, at
/// its start.
pub(super) fn ended(pod: &Pod, status: &PodStatus) -> Option<Timestamp> {
    if status.generation != pod.generation {
        return None;
    }
    let stopped = status.desired_state() == DesiredState::Stopped;
    match &status.run {
        Some(run) if run.state() != PodRunState::Ended => None,
        Some(run) if run.generation == pod.generation || stopped => run.ended_at,
        Some(_) => None,
        None => pod.created_at.filter(|_| stopped),
    }
}

/// The time from which a pod is over by its restart policy, where it is: it
/// does not restart by itself, and [`ended`] says its status shows its end. A
/// pod being removed is not over, since its removal has been asked for.
pub(super) fn over(state: &ControlState, pod: &Pod) -> Option<Timestamp> {
    if is_removing(pod) {
        return None;
    }
    let spec = state.spec(&pod.spec_id)?;
    if spec.restart() == RestartPolicy::Always {
        return None;
    }
    ended(pod, state.status(&pod.id)?)
}

/// The pod whose time is up first, and that time: a pod that is over is kept
/// for its namespace's time after its run ended, an hour where the namespace
/// gives none. It reads the first pod of each namespace in the state's index.
pub fn next_removal(state: &ControlState) -> Option<(PodKey, Timestamp)> {
    state
        .over_pods()
        .iter()
        .filter_map(|(namespace, pods)| {
            let (seconds, nanos, key) = pods.get_min()?;
            let retention = state
                .namespace(namespace)
                .and_then(|namespace| namespace.namespace_config.as_ref())
                .and_then(|config| config.ended_run_retention)
                .unwrap_or(ENDED_RUN_RETENTION);
            let since = Timestamp {
                seconds: *seconds,
                nanos: *nanos,
            };
            Some((key.clone(), later(&since, &retention)))
        })
        .min_by(|(_, one), (_, other)| compare_times(one, other))
}
