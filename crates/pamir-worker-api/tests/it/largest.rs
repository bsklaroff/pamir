//! The largest records that `pamir_records::limits` allows, and what is
//! worked out from them. Every struct is written out whole, with no
//! `..Default::default()`, so a field added to the schema stops this test
//! compiling until it is given its largest value here. Whether the field
//! needs a limit is for its author to decide, in `pamir_records::limits`.

use std::{
    collections::HashMap,
    error::Error,
    fmt::Write,
    iter::{once, repeat_n},
};

use insta::assert_snapshot;
use pamir_records::{
    control::{
        check_spec, fill_namespace_config, fill_spec, fill_worker_config,
        schema::{Namespace, RegistryKey, RegistryLimits, TenantLimits},
    },
    files::{netwall::netwall_config, registry, relay},
    limits::{
        CALLER_LABELS, CALLERS, CONTAINERS, DENIED_DESTINATIONS, DURATION_SECONDS,
        END_MESSAGE_BYTES, EXEC_BYTES, EXEC_STRING_BYTES, HOST_ID, HOST_PATH_PREFIXES, LABEL_BYTES,
        LABELS, NAME_BYTES, NAMES, OPENINGS, PATH_BYTES, POD_ID, PUBLISHED_PORTS,
        REGISTRY_KEY_BYTES, REGISTRY_KEY_ID_BYTES, REGISTRY_KEYS, RESOLVERS, SOCKETS, SPEC_BYTES,
        check_namespace_limits, check_spec_limits, check_worker_config_limits,
    },
    shared::schema::{
        AddressPair, Caller, Container, ContainerUser, DesiredState, FileLimit, HostPath, LabelSet,
        Listener, Manager, Mount, MountPropagation, NamespaceConfig, NamespaceStatus, NetworkMode,
        Opening, Pod, PodListener, PodReference, PodResources, PodRun, PodRunContainer,
        PodRunContainerState, PodRunState, PodSpec, PodStatus, PublishedPort, RelayLimits,
        RestartPolicy, SocketFile, UnboundPort, Upstream, WorkerConfig, WorkerStatus, WorkloadUser,
        caller, listener, mount, opening, published_port, upstream,
    },
};
use pamir_state_files::{
    WriteError,
    registry::Namespace as RegistryNamespace,
    relay::{Machine, Namespace as RelayNamespace, Pod as RelayPod},
    status::{Machine as MachineStatus, MachineDigest, Reason, Unbound},
};
use pamir_worker_api::{
    LARGEST_MESSAGE,
    schema::{
        DesiredPod, ListPodRunsResponse, SyncRequest, SyncResponse, list_pod_runs_response,
        sync_request, sync_response,
    },
};
use prost::Message;
use prost_types::{Duration, Timestamp};

/// `length` bytes of `fill`.
fn text(length: usize, fill: char) -> String {
    repeat_n(fill, length).collect()
}

/// A name of `length` bytes of `fill` that ends in `number`, so that each
/// number gives another name.
fn numbered(length: usize, fill: char, number: usize) -> String {
    format!("{}{number:05}", text(length - 5, fill))
}

/// An absolute path of `length` bytes that ends in `number`.
fn path(length: usize, number: usize) -> String {
    format!("/{}", numbered(length - 1, 'd', number))
}

/// The latest time a record holds.
const LATEST: Timestamp = Timestamp {
    seconds: 253_402_300_799,
    nanos: 999_999_999,
};

/// The longest wait a record holds.
const LONGEST: Duration = Duration {
    seconds: DURATION_SECONDS,
    nanos: 999_999_999,
};

/// Labels at their limits, the `number`th set of `count`. A label's text
/// holds no character that JSON escapes, so the longest is any.
fn labels(count: usize, number: usize) -> HashMap<String, String> {
    (0..count)
        .map(|label| {
            (
                numbered(LABEL_BYTES, 'k', number * count + label),
                text(LABEL_BYTES, 'v'),
            )
        })
        .collect()
}

/// A caller at its limits: an operator pod's, whose manager's word is the
/// longer, by labels, which take more than a pod's name, naming its share of
/// the labels the callers name together.
fn caller(number: usize) -> Caller {
    Caller {
        manager: Manager::Operator.into(),
        who: Some(caller::Who::Labels(LabelSet {
            labels: labels(CALLER_LABELS / CALLERS, number),
        })),
    }
}

/// A pod's listener, by the longest names.
fn pod_listener() -> PodListener {
    PodListener {
        pod: text(63, 't'),
        listener: text(29, 'l'),
    }
}

/// A container whose name, which reaches the relay's pod file and a run's
/// status, is at its limit. Its text that reaches neither, its image, its
/// working directory, and its mounts, only fills the spec, as the
/// environment does, so only the first container's is at its limit.
fn container(number: usize) -> Container {
    let first = number == 0;
    Container {
        name: numbered(63, 'c', number),
        image: format!("sha256:{}", text(64, 'a')),
        command: Vec::new(),
        arguments: Vec::new(),
        environment: HashMap::new(),
        working_directory: if first {
            path(PATH_BYTES, number)
        } else {
            String::new()
        },
        user: Some(ContainerUser {
            uid: Some(HOST_ID),
            gid: Some(HOST_ID),
        }),
        mounts: if first {
            vec![Mount {
                destination: path(PATH_BYTES, number),
                read_only: true,
                source: Some(mount::Source::HostPath(HostPath {
                    path: path(PATH_BYTES, number),
                    propagation: MountPropagation::FromHost.into(),
                })),
            }]
        } else {
            Vec::new()
        },
        mounts_pod_directory: true,
        root_size_bytes: Some(u64::MAX),
        file_limit: Some(FileLimit {
            soft: u64::MAX,
            hard: u64::MAX,
        }),
        added_capabilities: vec![text(NAME_BYTES, 'a')],
        privileged: true,
        seccomp_unconfined: true,
        allow_privilege_escalation: true,
    }
}

/// The largest spec: every field that reaches the relay's pod file or a
/// run's status at its limit, and environment entries of the longest string
/// that exec takes filling it to [`SPEC_BYTES`].
fn largest_spec() -> PodSpec {
    let mut spec = PodSpec {
        id: String::new(),
        pod_id: String::new(),
        labels: labels(LABELS, 0),
        runtime: text(NAME_BYTES, 'r'),
        network: NetworkMode::Internet.into(),
        egress_proxy: Some(pod_listener()),
        listeners: vec![Listener {
            name: text(29, 'w'),
            form: Some(listener::Form::Port(65_535)),
            callers: (0..CALLERS).map(caller).collect(),
        }],
        upstreams: (1..SOCKETS)
            .map(|number| Upstream {
                name: numbered(29, 'u', number),
                to: Some(upstream::To::PodListener(pod_listener())),
                file: Some(SocketFile {
                    uid: HOST_ID,
                    gid: HOST_ID,
                    mode: Some(0o777),
                }),
            })
            .collect(),
        containers: (0..CONTAINERS).map(container).collect(),
        resources: Some(PodResources {
            memory_limit_bytes: Some(u64::MAX),
            swap_limit_bytes: Some(u64::MAX),
            process_limit: Some(u64::MAX),
        }),
        restart: RestartPolicy::Never.into(),
        auto_remove: true,
        stop_grace_period: Some(LONGEST),
        host_users: true,
        host_pid: true,
    };
    let entry = |number: usize| {
        let key = format!("E{number:05}");
        let value = text(EXEC_STRING_BYTES - key.len() - 1, 'e');
        (key, value)
    };
    let per_container = EXEC_BYTES / EXEC_STRING_BYTES;
    for number in 0.. {
        let (key, value) = entry(number);
        let mut grown = spec.clone();
        grown.containers[number / per_container]
            .environment
            .insert(key, value);
        if grown.encoded_len() > SPEC_BYTES {
            break;
        }
        spec = grown;
    }
    spec
}

/// The largest pod, by the longest names.
fn largest_pod() -> Pod {
    Pod {
        namespace: text(63, 'n'),
        name: text(63, 'p'),
        id: text(36, 'i'),
        manager: Manager::Operator.into(),
        generation: u64::MAX,
        spec_id: text(36, 's'),
        desired_state: DesiredState::Running.into(),
        created_at: Some(LATEST),
    }
}

/// The largest run of `spec`: every container started and exited, and every
/// field at its largest.
fn largest_run(spec: &PodSpec) -> PodRun {
    PodRun {
        number: u64::MAX,
        pod_id: text(36, 'i'),
        generation: u64::MAX,
        spec_id: text(36, 's'),
        state: PodRunState::Ended.into(),
        began_at: Some(LATEST),
        running_at: Some(LATEST),
        ended_at: Some(LATEST),
        end_reason: "machine-restarted".to_owned(),
        end_message: text(END_MESSAGE_BYTES, 'm'),
        netshim_wire_format: Some(u32::from(u8::MAX)),
        address: Some(AddressPair {
            block: 255,
            pair: 127,
        }),
        containers: once("netshim".to_owned())
            .chain(
                spec.containers
                    .iter()
                    .map(|container| container.name.clone()),
            )
            .map(|name| PodRunContainer {
                name,
                state: PodRunContainerState::Exited.into(),
                starts: u32::MAX,
                started_at: Some(LATEST),
                exited_at: Some(LATEST),
                exit_status: Some(u32::MAX),
                out_of_memory: true,
                project_id: Some(u32::MAX),
            })
            .collect(),
        id_block: Some(u32::MAX),
    }
}

/// The largest namespace's section of the config.
fn largest_namespace() -> Namespace {
    Namespace {
        namespace_config: Some(NamespaceConfig {
            namespace: text(63, 'n'),
            id: text(36, 'i'),
            generation: 0,
            api_callers: (0..CALLERS / 2).map(caller).collect(),
            registry_callers: (CALLERS / 2..CALLERS).map(caller).collect(),
            resolvers: (0..RESOLVERS)
                .map(|number| format!("ffff:ffff:ffff:ffff:ffff:ffff:ffff:{number:04x}"))
                .collect(),
            pod_connection_limit: Some(u32::MAX),
            ended_run_retention: Some(LONGEST),
            host_path_prefixes: (0..HOST_PATH_PREFIXES)
                .map(|number| path(PATH_BYTES, number))
                .collect(),
            workload_user: Some(WorkloadUser {
                uid: Some(POD_ID),
                gid: Some(POD_ID),
                host_uid: HOST_ID,
                host_gid: HOST_ID,
            }),
        }),
        tenant_limits: Some(TenantLimits {
            runtimes: (0..NAMES)
                .map(|number| numbered(NAME_BYTES, 'r', number))
                .collect(),
            network_modes: vec![NetworkMode::None.into(), NetworkMode::Internet.into()],
            capabilities: (0..NAMES)
                .map(|number| numbered(NAME_BYTES, 'c', number))
                .collect(),
            gvisor_root_size_bytes: Some(u64::MAX),
            runc_root_size_bytes: Some(u64::MAX),
            scratch_size_bytes: Some(u64::MAX),
            memory_bytes: Some(u64::MAX),
            swap_bytes: Some(u64::MAX),
        }),
        host_group: text(NAME_BYTES, 'g'),
        registry_keys: (0..REGISTRY_KEYS)
            .map(|number| RegistryKey {
                id: numbered(REGISTRY_KEY_ID_BYTES, 'k', number),
                // JSON writes a line break in two bytes, as it does `"` and
                // `\`, the other characters of a key that it escapes.
                public_key: text(REGISTRY_KEY_BYTES, '\n'),
            })
            .collect(),
        registry_limits: Some(RegistryLimits {
            push_bytes: Some(u64::MAX),
            repository_bytes: Some(u64::MAX),
            namespace_bytes: Some(u64::MAX),
        }),
    }
}

/// The largest worker's config.
fn largest_worker_config() -> WorkerConfig {
    WorkerConfig {
        generation: 0,
        openings: (0..OPENINGS)
            .map(|number| Opening {
                name: numbered(NAME_BYTES, 'o', number),
                serves: Some(opening::Serves::OperatorPod(PodReference {
                    namespace: text(63, 'n'),
                    name: text(63, 'p'),
                })),
                destination: "255.255.255.255/32".to_owned(),
                port: 65_535,
            })
            .collect(),
        denied_destinations: (0..DENIED_DESTINATIONS)
            .map(|number| format!("100.{}.{}.255/32", 100 + number / 256, number % 256))
            .collect(),
        disable_forward_rule: true,
        published_ports: (64_512..)
            .take(PUBLISHED_PORTS)
            .map(|port| PublishedPort {
                address: "255.255.255.254".to_owned(),
                port,
                namespace: text(63, 'n'),
                to: Some(published_port::To::PodListener(pod_listener())),
            })
            .collect(),
        relay_limits: Some(RelayLimits {
            connections: Some(u32::MAX),
            tenant_connections: Some(u32::MAX),
            published_port_connections: Some(u32::MAX),
            pipes: Some(u32::MAX),
        }),
        output_bytes_per_second: Some(u64::MAX),
        output_size_bytes: Some(u64::MAX),
        store_reserve_bytes: Some(u64::MAX),
        pod_directory_size_bytes: Some(u64::MAX),
        lookup_name_limit: Some(u32::MAX),
    }
}

/// The length of a file written, or of one too long to be written.
fn length(written: Result<Vec<u8>, WriteError>) -> Result<usize, WriteError> {
    match written {
        Ok(bytes) => Ok(bytes.len()),
        Err(WriteError::Length { length, .. }) => Ok(length),
        Err(error) => Err(error),
    }
}

/// The largest records the limits allow, each checked against the limits as
/// the control role checks them, and each file and message worked out from
/// them, beside its cap. A file past its length fails to be written.
#[test]
fn the_largest_records_fit() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut size = |what: &str, bytes: usize, cap: usize| {
        let fits = if bytes <= cap { "fits" } else { "too large" };
        writeln!(seen, "{what}: {bytes} of {cap} bytes, {fits}")
    };
    let namespace = largest_namespace();
    check_namespace_limits(&namespace)?;
    let spec = largest_spec();
    check_spec_limits(&spec)?;
    check_spec(&spec, Manager::Operator, &namespace)?;
    let worker_config = largest_worker_config();
    check_worker_config_limits(&worker_config)?;

    let filled = fill_spec(&spec, &namespace);
    let pod = largest_pod();
    let run = largest_run(&filled);
    size(
        "the relay's pod file",
        length(relay::pod_file(&pod, &run, &filled, "100.127.0.0/16")?.write())?,
        RelayPod::MAXIMUM_LENGTH,
    )?;
    let config = fill_namespace_config(&namespace.namespace_config.clone().unwrap_or_default());
    size(
        "the relay's namespace file",
        length(relay::namespace_file(&config)?.write())?,
        RelayNamespace::MAXIMUM_LENGTH,
    )?;
    size(
        "the registry's namespace file",
        length(registry::namespace_file(&namespace)?.write())?,
        RegistryNamespace::MAXIMUM_LENGTH,
    )?;
    let worker = fill_worker_config(&worker_config);
    let machine = relay::machine_file(&worker)?;
    let machine_bytes = machine.write();
    size(
        "the relay's machine file",
        length(machine_bytes.clone())?,
        Machine::MAXIMUM_LENGTH,
    )?;
    // `"` is the character of a reason that JSON escapes, into two bytes.
    let reason = Reason::new(text(Reason::MAXIMUM_LENGTH, '"'))?;
    let answer = MachineStatus::new(
        MachineDigest::of(&machine_bytes?),
        machine
            .host_ports()
            .iter()
            .map(|port| Unbound {
                address: port.address,
                port: port.port,
                reason: reason.clone(),
            })
            .collect(),
    )?;
    size(
        "the relay's answer to the machine file",
        length(answer.write())?,
        MachineStatus::MAXIMUM_LENGTH,
    )?;
    netwall_config(&worker)?;

    for (what, request) in [
        (
            "a desired pod",
            sync_request::Statement::DesiredPod(DesiredPod {
                pod: Some(pod.clone()),
                spec: Some(filled.clone()),
            }),
        ),
        (
            "a namespace's config",
            sync_request::Statement::NamespaceConfig(config),
        ),
        (
            "the worker's config",
            sync_request::Statement::WorkerConfig(worker),
        ),
    ] {
        let message = SyncRequest {
            statement: Some(request),
        };
        size(what, message.encoded_len(), LARGEST_MESSAGE)?;
    }
    for (what, response) in [
        (
            "a pod's status",
            sync_response::Statement::PodStatus(PodStatus {
                pod_id: text(36, 'i'),
                generation: u64::MAX,
                desired_state: DesiredState::Running.into(),
                spec_id: text(36, 's'),
                run: Some(run.clone()),
                relay_failure: text(END_MESSAGE_BYTES, 'f'),
                waiting_until: Some(LATEST),
            }),
        ),
        (
            "the worker's status",
            sync_response::Statement::WorkerStatus(WorkerStatus {
                generation: u64::MAX,
                problems: vec![text(END_MESSAGE_BYTES, 'q'); 2],
                unbound_ports: (0..PUBLISHED_PORTS)
                    .map(|_| UnboundPort {
                        address: "255.255.255.254".to_owned(),
                        port: 65_535,
                        message: text(Reason::MAXIMUM_LENGTH, 'f'),
                    })
                    .collect(),
            }),
        ),
        (
            "a namespace's status",
            sync_response::Statement::NamespaceStatus(NamespaceStatus {
                namespace: text(63, 'n'),
                namespace_id: text(36, 'i'),
                generation: u64::MAX,
                problems: vec![text(END_MESSAGE_BYTES, 'q'); 2],
                id_block: Some(u32::MAX),
            }),
        ),
    ] {
        let message = SyncResponse {
            statement: Some(response),
        };
        size(what, message.encoded_len(), LARGEST_MESSAGE)?;
    }
    for (what, record) in [
        (
            "a kept spec",
            list_pod_runs_response::Record::PodSpec(filled),
        ),
        ("a kept run", list_pod_runs_response::Record::PodRun(run)),
    ] {
        let message = ListPodRunsResponse {
            record: Some(record),
        };
        size(what, message.encoded_len(), LARGEST_MESSAGE)?;
    }
    assert_snapshot!(seen, @"
    the relay's pod file: 896941 of 1048576 bytes, fits
    the relay's namespace file: 604051 of 1048576 bytes, fits
    the registry's namespace file: 534186 of 1048576 bytes, fits
    the relay's machine file: 319803 of 1048576 bytes, fits
    the relay's answer to the machine file: 2188421 of 4194304 bytes, fits
    a desired pod: 4086111 of 16777216 bytes, fits
    a namespace's config: 4613927 of 16777216 bytes, fits
    the worker's config: 1193330 of 16777216 bytes, fits
    a pod's status: 130409 of 16777216 bytes, fits
    the worker's status: 1084437 of 16777216 bytes, fits
    a namespace's status: 8321 of 16777216 bytes, fits
    a kept spec: 4085867 of 16777216 bytes, fits
    a kept run: 126202 of 16777216 bytes, fits
    ");
    Ok(())
}
