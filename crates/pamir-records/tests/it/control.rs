//! The control role's decisions, its plain functions, and its records in a
//! store.

use std::{error::Error, fmt::Write as _};

use insta::assert_snapshot;
use pamir_database::{Database, Outcome, Record, Records, Settings, Write};
use pamir_records::{
    control::{
        AllStatuses, Configuration, Control, ControlChange, ControlRecord, ControlState, Removal,
        Start, check_spec, desired_pods, fill_spec, fill_worker_config, next_removal, phase,
        schema::{Namespace, RegistryKey, TenantLimits},
    },
    shared::{
        PodKey,
        schema::{
            Caller, Container, ContainerUser, DesiredState, FileLimit, HostPath, Listener, Manager,
            Mount, MountPropagation, NamespaceConfig, NamespaceStatus, NetworkMode, Opening,
            PodListener, PodResources, PodRun, PodRunState, PodSpec, PodStatus, PublishedPort,
            RestartPolicy, Scratch, SocketFile, Upstream, WorkerConfig, WorkerStatus, WorkloadUser,
            caller, listener, mount, opening, published_port, upstream,
        },
    },
};
use pamir_service_lifecycle::TestThreads;
use prost_types::{Duration, Timestamp};
use tempfile::tempdir_in;

fn at(seconds: i64) -> Timestamp {
    Timestamp { seconds, nanos: 0 }
}

/// Decides `change` against `state`, applies what it writes, and gives a line
/// of what came of it.
fn hand(state: &mut ControlState, change: ControlChange) -> String {
    match Control::decide(state, change) {
        Ok((effects, writes)) => {
            for write in &writes {
                Control::apply(state, write, 0);
            }
            format!("stored {} writes: {effects:?}", writes.len())
        }
        Err(refusal) => format!("refused: {refusal}"),
    }
}

/// The namespaces and pods of `state`, a line each.
fn described(state: &ControlState) -> String {
    let mut lines = String::new();
    for (name, namespace) in state.namespaces() {
        let config = namespace.namespace_config.clone().unwrap_or_default();
        let _ = writeln!(
            lines,
            "namespace {name} {} generation {}",
            config.id, config.generation
        );
    }
    if let Some(config) = state.worker_config() {
        let _ = writeln!(lines, "worker config generation {}", config.generation);
    }
    for pod in state.pods().values() {
        let _ = writeln!(
            lines,
            "pod {}.{} {} generation {} {:?} spec {}{} status {:?}",
            pod.namespace,
            pod.name,
            pod.id,
            pod.generation,
            pod.desired_state(),
            pod.spec_id,
            if state.spec(&pod.spec_id).is_some() {
                ""
            } else {
                " (missing)"
            },
            state.status(&pod.id).map(|status| (
                status.generation,
                status.run.as_ref().map(|run| run.state())
            ))
        );
    }
    lines
}

fn namespace(name: &str) -> Namespace {
    Namespace {
        namespace_config: Some(NamespaceConfig {
            namespace: name.to_owned(),
            id: format!("{name}-id"),
            ..NamespaceConfig::default()
        }),
        tenant_limits: Some(TenantLimits {
            runtimes: vec!["runsc".to_owned()],
            network_modes: vec![NetworkMode::None.into()],
            memory_bytes: Some(1 << 30),
            ..TenantLimits::default()
        }),
        ..Namespace::default()
    }
}

/// A spec of one container, from the image whose digest repeats the two
/// hexadecimal digits of `image`.
fn spec(image: &str, restart: RestartPolicy) -> PodSpec {
    PodSpec {
        runtime: "runsc".to_owned(),
        restart: restart.into(),
        containers: vec![Container {
            name: "app".to_owned(),
            image: format!("sha256:{}", image.repeat(32)),
            ..Container::default()
        }],
        ..PodSpec::default()
    }
}

fn key(name: &str) -> PodKey {
    PodKey {
        namespace: "shop".to_owned(),
        name: name.to_owned(),
    }
}

fn start(name: &str, id: &str, spec: PodSpec) -> ControlChange {
    ControlChange::Start(Start {
        key: key(name),
        manager: Manager::Tenant,
        spec,
        pod_id: id.to_owned(),
        spec_id: format!("{id}-spec"),
        now: at(1),
    })
}

/// A worker's status of a pod at `generation`, with its run in `state`.
fn status(pod_id: &str, generation: u64, spec_id: &str, state: PodRunState) -> PodStatus {
    PodStatus {
        pod_id: pod_id.to_owned(),
        generation,
        desired_state: DesiredState::Running.into(),
        spec_id: spec_id.to_owned(),
        run: Some(PodRun {
            number: 7,
            pod_id: pod_id.to_owned(),
            generation,
            spec_id: spec_id.to_owned(),
            state: state.into(),
            ended_at: (state == PodRunState::Ended).then_some(at(100)),
            ..PodRun::default()
        }),
        ..PodStatus::default()
    }
}

/// A worker's status of a pod stopped at `generation`, whose last run is of
/// the generation before it, or that has had none.
fn stopped(pod_id: &str, generation: u64, last: Option<PodRunState>) -> PodStatus {
    let spec_id = format!("{pod_id}-spec");
    PodStatus {
        generation,
        desired_state: DesiredState::Stopped.into(),
        run: last.and_then(|state| status(pod_id, generation - 1, &spec_id, state).run),
        ..status(pod_id, generation, &spec_id, PodRunState::Ended)
    }
}

/// A change to the config: puts and removes in one change, a generation that
/// rises only where the part a worker is sent changes, a namespace that keeps
/// its id through a change and takes another where it is made again, and each
/// refusal leaving nothing of its change: a host path prefix that is not a host
/// path, a caller with no manager, and a config of which a message to the
/// registry or the relay could not be made, such as two keys of one id, a
/// resolver that is not an address, a published port with no port, or an
/// opening to no address, among them, and a config past the limits: more
/// registry keys, network modes, or published ports than are taken, and a key's
/// id that is not ASCII.
#[test]
fn changes_the_config() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    let worker_config = WorkerConfig {
        published_ports: vec![PublishedPort {
            address: "127.0.0.1".to_owned(),
            port: 5000,
            namespace: "shop".to_owned(),
            to: Some(published_port::To::Registry(Default::default())),
        }],
        openings: vec![Opening {
            name: "dns".to_owned(),
            serves: Some(opening::Serves::Namespace("shop".to_owned())),
            destination: "1.1.1.1".to_owned(),
            port: 53,
        }],
        ..WorkerConfig::default()
    };
    let mut limited = namespace("shop");
    if let Some(limits) = &mut limited.tenant_limits {
        limits.memory_bytes = Some(1 << 31);
    }
    let mut resolving = namespace("shop");
    if let Some(config) = &mut resolving.namespace_config {
        config.id = "shop-id-2".to_owned();
        config.resolvers = vec!["9.9.9.9".to_owned()];
    }
    let mut unidentified = namespace("unidentified");
    if let Some(config) = &mut unidentified.namespace_config {
        config.id = String::new();
    }
    let mut made_again = namespace("edge");
    if let Some(config) = &mut made_again.namespace_config {
        config.id = "edge-id-2".to_owned();
    }
    let mut rooted = namespace("root");
    if let Some(config) = &mut rooted.namespace_config {
        config.workload_user = Some(WorkloadUser {
            uid: Some(1000),
            gid: Some(1000),
            host_uid: 0,
            host_gid: 1000,
        });
    }
    let mut unmapped = namespace("unmapped");
    if let Some(config) = &mut unmapped.namespace_config {
        config.workload_user = Some(WorkloadUser {
            uid: Some(65_536),
            gid: Some(1000),
            host_uid: 1000,
            host_gid: 1000,
        });
    }
    let mut idless = namespace("idless");
    if let Some(config) = &mut idless.namespace_config {
        config.workload_user = Some(WorkloadUser {
            uid: Some(1000),
            gid: Some(1000),
            host_uid: 1000,
            host_gid: u32::MAX,
        });
    }
    let mut unkept = namespace("unkept");
    if let Some(config) = &mut unkept.namespace_config {
        config.ended_run_retention = Some(Duration {
            seconds: -1,
            nanos: 0,
        });
    }
    let mut climbing = namespace("climbing");
    if let Some(config) = &mut climbing.namespace_config {
        config.host_path_prefixes = vec!["/srv/../etc".to_owned()];
    }
    let mut keyed_twice = namespace("keyed");
    keyed_twice.registry_keys = vec![
        RegistryKey {
            id: "k".to_owned(),
            public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
        },
        RegistryKey {
            id: "k".to_owned(),
            public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
        },
    ];
    let mut keyed_much = namespace("keyed-much");
    keyed_much.registry_keys = (0..33)
        .map(|number| RegistryKey {
            id: format!("key-{number}"),
            public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
        })
        .collect();
    let mut accented = namespace("accented");
    accented.registry_keys = vec![RegistryKey {
        id: "a\u{e9}b".to_owned(),
        public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
    }];
    let mut moded = namespace("moded");
    if let Some(limits) = &mut moded.tenant_limits {
        limits.network_modes = vec![NetworkMode::None.into(); 65];
    }
    let mut published_much = worker_config.clone();
    published_much.published_ports = (6000..7025)
        .map(|port| PublishedPort {
            address: "127.0.0.1".to_owned(),
            port,
            namespace: "shop".to_owned(),
            to: Some(published_port::To::Registry(Default::default())),
        })
        .collect();
    let mut unaddressed = worker_config.clone();
    unaddressed.openings[0].destination = "not an address".to_owned();
    let mut misresolved = namespace("resolving");
    if let Some(config) = &mut misresolved.namespace_config {
        config.resolvers = vec!["dns.example".to_owned()];
    }
    let mut numbered = namespace("numbered");
    if let Some(config) = &mut numbered.namespace_config {
        config.generation = 7;
    }
    let mut numbered_worker = worker_config.clone();
    numbered_worker.generation = 7;
    let mut opened_twice = worker_config.clone();
    opened_twice
        .openings
        .push(worker_config.openings[0].clone());
    let mut published_twice = worker_config.clone();
    published_twice
        .published_ports
        .push(worker_config.published_ports[0].clone());
    let mut portless = worker_config.clone();
    portless.published_ports[0].port = 0;
    let mut unmanaged = namespace("unmanaged");
    if let Some(config) = &mut unmanaged.namespace_config {
        config.registry_callers = vec![Caller {
            manager: 0,
            who: Some(caller::Who::Pod("builder".to_owned())),
        }];
    }
    for (label, configuration) in [
        (
            "two namespaces and the worker's config",
            Configuration {
                namespaces: vec![namespace("shop"), namespace("edge")],
                worker_config: Some(worker_config.clone()),
                ..Configuration::default()
            },
        ),
        (
            "the same again",
            Configuration {
                namespaces: vec![namespace("shop"), namespace("edge")],
                worker_config: Some(worker_config.clone()),
                ..Configuration::default()
            },
        ),
        (
            "a limit a worker is not sent",
            Configuration {
                namespaces: vec![limited],
                ..Configuration::default()
            },
        ),
        (
            "resolvers a worker is sent",
            Configuration {
                namespaces: vec![resolving],
                ..Configuration::default()
            },
        ),
        (
            "a namespace whose caller gives its generation",
            Configuration {
                namespaces: vec![numbered],
                ..Configuration::default()
            },
        ),
        (
            "a worker's config whose caller gives its generation",
            Configuration {
                worker_config: Some(numbered_worker),
                ..Configuration::default()
            },
        ),
        (
            "two openings of one name",
            Configuration {
                worker_config: Some(opened_twice),
                ..Configuration::default()
            },
        ),
        (
            "two published ports at one address",
            Configuration {
                worker_config: Some(published_twice),
                ..Configuration::default()
            },
        ),
        (
            "a namespace with no id",
            Configuration {
                namespaces: vec![unidentified],
                ..Configuration::default()
            },
        ),
        (
            "a workload user that is root",
            Configuration {
                namespaces: vec![rooted],
                ..Configuration::default()
            },
        ),
        (
            "a workload user past a pod's ids",
            Configuration {
                namespaces: vec![unmapped],
                ..Configuration::default()
            },
        ),
        (
            "a workload user of the group that means none",
            Configuration {
                namespaces: vec![idless],
                ..Configuration::default()
            },
        ),
        (
            "a time to keep runs below zero",
            Configuration {
                namespaces: vec![unkept],
                ..Configuration::default()
            },
        ),
        (
            "a host path prefix that climbs out",
            Configuration {
                namespaces: vec![climbing],
                ..Configuration::default()
            },
        ),
        (
            "a caller with no manager",
            Configuration {
                namespaces: vec![unmanaged],
                ..Configuration::default()
            },
        ),
        (
            "two registry keys of one id",
            Configuration {
                namespaces: vec![keyed_twice],
                ..Configuration::default()
            },
        ),
        (
            "more registry keys than are taken",
            Configuration {
                namespaces: vec![keyed_much],
                ..Configuration::default()
            },
        ),
        (
            "a key's id that is not ASCII",
            Configuration {
                namespaces: vec![accented],
                ..Configuration::default()
            },
        ),
        (
            "more network modes than are taken",
            Configuration {
                namespaces: vec![moded],
                ..Configuration::default()
            },
        ),
        (
            "more published ports than are taken",
            Configuration {
                worker_config: Some(published_much),
                ..Configuration::default()
            },
        ),
        (
            "an opening to no address",
            Configuration {
                worker_config: Some(unaddressed),
                ..Configuration::default()
            },
        ),
        (
            "a resolver that is not an address",
            Configuration {
                namespaces: vec![misresolved],
                ..Configuration::default()
            },
        ),
        (
            "a published port with no port",
            Configuration {
                worker_config: Some(portless),
                ..Configuration::default()
            },
        ),
        (
            "a namespace named twice",
            Configuration {
                namespaces: vec![namespace("edge")],
                removed_namespaces: vec!["edge".to_owned()],
                ..Configuration::default()
            },
        ),
        (
            "a namespace a port leads into, removed",
            Configuration {
                removed_namespaces: vec!["shop".to_owned()],
                ..Configuration::default()
            },
        ),
        (
            "a namespace removed, and another made",
            Configuration {
                namespaces: vec![namespace("cache")],
                removed_namespaces: vec!["edge".to_owned()],
                ..Configuration::default()
            },
        ),
        (
            "the namespace removed, made again",
            Configuration {
                namespaces: vec![made_again],
                ..Configuration::default()
            },
        ),
    ] {
        writeln!(
            seen,
            "{label}: {}",
            hand(&mut state, ControlChange::Configure(configuration))
        )?;
    }
    writeln!(
        seen,
        "{}",
        hand(
            &mut state,
            start("web", "id-1", spec("aa", RestartPolicy::Always))
        )
    )?;
    writeln!(
        seen,
        "a namespace that holds a pod, removed: {}",
        hand(
            &mut state,
            ControlChange::Configure(Configuration {
                removed_namespaces: vec!["shop".to_owned()],
                ..Configuration::default()
            })
        )
    )?;
    seen.push_str(&described(&state));
    assert_snapshot!(seen, @r#"
    two namespaces and the worker's config: stored 3 writes: [SendNamespaceConfig { namespace: "shop" }, SendNamespaceConfig { namespace: "edge" }, SendWorkerConfig, ConfigChanged]
    the same again: stored 0 writes: []
    a limit a worker is not sent: stored 1 writes: [ConfigChanged]
    resolvers a worker is sent: stored 1 writes: [SendNamespaceConfig { namespace: "shop" }, ConfigChanged]
    a namespace whose caller gives its generation: refused: `namespace_config.generation` is set by Pamir
    a worker's config whose caller gives its generation: refused: `worker_config.generation` is set by Pamir
    two openings of one name: refused: the opening `dns` is named twice
    two published ports at one address: refused: the published port 127.0.0.1:5000 is named twice
    a namespace with no id: refused: `namespace_config.id` is not set
    a workload user that is root: refused: the workload user of `root` is the host's root: name another host uid and gid
    a workload user past a pod's ids: refused: `namespace_config.workload_user.uid`: it is 65536, and at most 65535 is taken
    a workload user of the group that means none: refused: `namespace_config.workload_user.host_gid`: it is 4294967295, and at most 4294967294 is taken
    a time to keep runs below zero: refused: `namespace_config.ended_run_retention`: it is -1 s and 0 ns, and a duration is from 0 to 315576000000 s, with fewer than 1,000,000,000 ns
    a host path prefix that climbs out: refused: `/srv/../etc`: a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`
    a caller with no manager: refused: `namespace_config.registry_callers.manager` is not set
    two registry keys of one id: refused: what the registry is told of `keyed` could not be made: two of the `keys` have the id "k"
    more registry keys than are taken: refused: `registry_keys`: it holds 33 items, and at most 32 are taken
    a key's id that is not ASCII: refused: `registry_keys[aéb].id`: a key's id holds printable ASCII
    more network modes than are taken: refused: `tenant_limits.network_modes`: it holds 65 items, and at most 64 are taken
    more published ports than are taken: refused: `published_ports`: it holds 1025 items, and at most 1024 are taken
    an opening to no address: refused: the netwall's tables could not be made: `openings.destination`: `not an address`: `not an address` is not an IPv4 address or prefix
    a resolver that is not an address: refused: what the relay is told of `resolving` could not be made: `resolvers`: `dns.example`: invalid IP address syntax
    a published port with no port: refused: what the relay is told of the machine could not be made: `published_ports.port`: 0 is no port
    a namespace named twice: refused: the change names the namespace `edge` twice
    a namespace a port leads into, removed: refused: the opening `dns` names the namespace `shop`, and after this change no namespace has that name
    a namespace removed, and another made: stored 2 writes: [SendNamespaceConfig { namespace: "cache" }, SendNamespaceRemoved { namespace: "edge" }, ConfigChanged]
    the namespace removed, made again: stored 1 writes: [SendNamespaceConfig { namespace: "edge" }, ConfigChanged]
    stored 2 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    a namespace that holds a pod, removed: refused: the namespace `shop` holds pods: it can be removed once they are gone
    namespace cache cache-id generation 1
    namespace edge edge-id-2 generation 1
    namespace shop shop-id generation 2
    worker config generation 1
    pod shop.web id-1 generation 1 Running spec id-1-spec status None
    "#);
    Ok(())
}

/// What a worker says of configs. A full sync in which it reports no status of
/// a namespace drops the one stored, since the worker does not hold its config,
/// and the status of a namespace that is gone is not taken, also where another
/// was made under its name, whose config is then at generation 1. A config that
/// changes takes a generation above any that the worker reported, as after the
/// control role's store was put back from an older copy, so no earlier status
/// stands for it.
#[test]
fn takes_what_a_worker_says_of_configs() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    let all_statuses = |worker, namespaces| {
        ControlChange::TakeAllStatuses(AllStatuses {
            worker,
            namespaces,
            pods: Vec::new(),
        })
    };
    let said = |namespace: &str, id: &str, generation| NamespaceStatus {
        namespace: namespace.to_owned(),
        namespace_id: id.to_owned(),
        generation,
        ..NamespaceStatus::default()
    };
    let configured = |number: u64| {
        let mut shop = namespace("shop");
        if let Some(config) = &mut shop.namespace_config {
            config.resolvers = vec![format!("10.0.0.{number}")];
        }
        ControlChange::Configure(Configuration {
            namespaces: vec![shop],
            worker_config: Some(WorkerConfig {
                store_reserve_bytes: Some(number),
                ..WorkerConfig::default()
            }),
            ..Configuration::default()
        })
    };
    let mut made_again = namespace("shop");
    if let Some(config) = &mut made_again.namespace_config {
        config.id = "shop-id-2".to_owned();
    }
    for (label, change) in [
        ("a config", configured(1)),
        (
            "all statuses of a worker ahead of the store",
            all_statuses(
                Some(WorkerStatus {
                    generation: 4,
                    ..WorkerStatus::default()
                }),
                vec![said("shop", "shop-id", 3)],
            ),
        ),
        ("another config", configured(2)),
        (
            "the status of a namespace that is gone",
            ControlChange::TakeNamespaceStatus(said("gone", "gone-id", 1)),
        ),
        (
            "all statuses at the last generation",
            all_statuses(
                Some(WorkerStatus {
                    generation: u64::MAX,
                    ..WorkerStatus::default()
                }),
                vec![said("shop", "shop-id", u64::MAX)],
            ),
        ),
        (
            "another config, which has no generation left",
            configured(3),
        ),
        (
            "all statuses, with none of a namespace",
            all_statuses(None, Vec::new()),
        ),
        (
            "the namespace removed",
            ControlChange::Configure(Configuration {
                removed_namespaces: vec!["shop".to_owned()],
                worker_config: Some(WorkerConfig::default()),
                ..Configuration::default()
            }),
        ),
        (
            "made again",
            ControlChange::Configure(Configuration {
                namespaces: vec![made_again],
                ..Configuration::default()
            }),
        ),
        (
            "the status of the one removed",
            ControlChange::TakeNamespaceStatus(said("shop", "shop-id", 4)),
        ),
        (
            "the status of the one made again",
            ControlChange::TakeNamespaceStatus(said("shop", "shop-id-2", 1)),
        ),
        (
            "all statuses, with that of the one removed",
            all_statuses(None, vec![said("shop", "shop-id", 4)]),
        ),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
        writeln!(
            seen,
            "  shop at {:?}, the worker's config at {:?}, statuses {:?}",
            state
                .namespace("shop")
                .and_then(|namespace| namespace.namespace_config.as_ref())
                .map(|config| config.generation),
            state.worker_config().map(|config| config.generation),
            state
                .namespace_statuses()
                .values()
                .map(|status| (&status.namespace, status.generation))
                .collect::<Vec<_>>()
        )?;
    }
    assert_snapshot!(seen, @r#"
    a config: stored 2 writes: [SendNamespaceConfig { namespace: "shop" }, SendWorkerConfig, ConfigChanged]
      shop at Some(1), the worker's config at Some(1), statuses []
    all statuses of a worker ahead of the store: stored 2 writes: []
      shop at Some(1), the worker's config at Some(1), statuses [("shop", 3)]
    another config: stored 2 writes: [SendNamespaceConfig { namespace: "shop" }, SendWorkerConfig, ConfigChanged]
      shop at Some(4), the worker's config at Some(5), statuses [("shop", 3)]
    the status of a namespace that is gone: stored 0 writes: []
      shop at Some(4), the worker's config at Some(5), statuses [("shop", 3)]
    all statuses at the last generation: stored 2 writes: []
      shop at Some(4), the worker's config at Some(5), statuses [("shop", 18446744073709551615)]
    another config, which has no generation left: stored 2 writes: [SendNamespaceConfig { namespace: "shop" }, SendWorkerConfig, ConfigChanged]
      shop at Some(18446744073709551615), the worker's config at Some(18446744073709551615), statuses [("shop", 18446744073709551615)]
    all statuses, with none of a namespace: stored 1 writes: []
      shop at Some(18446744073709551615), the worker's config at Some(18446744073709551615), statuses []
    the namespace removed: stored 2 writes: [SendWorkerConfig, SendNamespaceRemoved { namespace: "shop" }, ConfigChanged]
      shop at None, the worker's config at Some(18446744073709551615), statuses []
    made again: stored 1 writes: [SendNamespaceConfig { namespace: "shop" }, ConfigChanged]
      shop at Some(1), the worker's config at Some(18446744073709551615), statuses []
    the status of the one removed: stored 0 writes: []
      shop at Some(1), the worker's config at Some(18446744073709551615), statuses []
    the status of the one made again: stored 1 writes: []
      shop at Some(1), the worker's config at Some(18446744073709551615), statuses [("shop", 1)]
    all statuses, with that of the one removed: stored 1 writes: []
      shop at Some(1), the worker's config at Some(18446744073709551615), statuses []
    "#);
    Ok(())
}

/// What callers ask of pods, and the control role's rule for what a worker
/// reports: a start, a start with the same spec answered as it stands, even
/// under limits that no longer allow it or with a default written out, one with
/// another refused, also where only the limits' defaults changed, a restart
/// with a new spec, a stop, a removal refused until the pod is stopped, a
/// status ahead of the store, one at the last generation a pod has, after which
/// a restart is refused, and a pod whose spec asks to be removed at its end,
/// whose removal is asked of its worker when the worker reports the end, also
/// where it is stopped before a restart's run begins. A status ahead of the
/// store starts no pod that the store has stopped.
#[test]
fn keeps_pods() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    hand(
        &mut state,
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop")],
            ..Configuration::default()
        }),
    );
    let mut ends = spec("bb", RestartPolicy::Never);
    ends.auto_remove = true;
    let ends_again = ends.clone();
    let mut narrowed = namespace("shop");
    if let Some(limits) = &mut narrowed.tenant_limits {
        limits.runtimes = vec!["runc".to_owned()];
    }
    let mut widened = namespace("shop");
    if let Some(limits) = &mut widened.tenant_limits {
        limits.runtimes = vec!["runc".to_owned(), "runsc".to_owned()];
        limits.memory_bytes = Some(2 << 30);
    }
    for (label, change) in [
        (
            "a start",
            start("web", "id-1", spec("aa", RestartPolicy::Never)),
        ),
        (
            "two starts in one commit, the second",
            start("web", "id-2", spec("aa", RestartPolicy::Never)),
        ),
        (
            "the runtime taken from the namespace's limits",
            ControlChange::Configure(Configuration {
                namespaces: vec![narrowed],
                ..Configuration::default()
            }),
        ),
        (
            "the start sent again",
            start("web", "id-2", spec("aa", RestartPolicy::Never)),
        ),
        (
            "the start with a default written out",
            start(
                "web",
                "id-2",
                PodSpec {
                    stop_grace_period: Some(Duration {
                        seconds: 10,
                        nanos: 0,
                    }),
                    ..spec("aa", RestartPolicy::Never)
                },
            ),
        ),
        (
            "the same start by an operator",
            ControlChange::Start(Start {
                key: key("web"),
                manager: Manager::Operator,
                spec: spec("aa", RestartPolicy::Never),
                pod_id: "id-2".to_owned(),
                spec_id: "id-2-spec".to_owned(),
                now: at(1),
            }),
        ),
        (
            "the runtime given back, and another default for memory",
            ControlChange::Configure(Configuration {
                namespaces: vec![widened],
                ..Configuration::default()
            }),
        ),
        (
            "the start sent again under that default",
            start("web", "id-2", spec("aa", RestartPolicy::Never)),
        ),
        (
            "a start with another spec",
            start("web", "id-3", spec("cc", RestartPolicy::Never)),
        ),
        (
            "a start in no namespace",
            ControlChange::Start(Start {
                key: PodKey {
                    namespace: "none".to_owned(),
                    name: "web".to_owned(),
                },
                manager: Manager::Tenant,
                spec: spec("aa", RestartPolicy::Never),
                pod_id: "id-4".to_owned(),
                spec_id: "id-4-spec".to_owned(),
                now: at(1),
            }),
        ),
        (
            "a running status",
            ControlChange::TakePodStatus(status("id-1", 1, "id-1-spec", PodRunState::Running)),
        ),
        (
            "a removal while it runs",
            ControlChange::Remove {
                key: key("web"),
                by: Removal::Caller,
            },
        ),
        (
            "a restart with a new spec",
            ControlChange::Restart {
                key: key("web"),
                spec: Some(spec("dd", RestartPolicy::Never)),
                spec_id: "id-1-spec-2".to_owned(),
            },
        ),
        ("a stop", ControlChange::Stop { key: key("web") }),
        (
            "a status of a generation ahead of the store",
            ControlChange::TakePodStatus(status("id-1", 5, "id-1-spec-2", PodRunState::Ended)),
        ),
        (
            "a status of a pod not asked for",
            ControlChange::TakePodStatus(status("id-9", 1, "x", PodRunState::Running)),
        ),
        (
            "the retention sweep's removal of a pod not over",
            ControlChange::Remove {
                key: key("web"),
                by: Removal::Retention,
            },
        ),
        (
            "a pod whose spec asks removal at its end",
            start("job", "id-5", ends),
        ),
        (
            "its end",
            ControlChange::TakePodStatus(status("id-5", 1, "id-5-spec", PodRunState::Ended)),
        ),
        (
            "a removal by its caller",
            ControlChange::Remove {
                key: key("web"),
                by: Removal::Caller,
            },
        ),
        (
            "a pod whose spec asks removal, restarted",
            start("again", "id-10", ends_again),
        ),
        (
            "its restart",
            ControlChange::Restart {
                key: key("again"),
                spec: None,
                spec_id: String::new(),
            },
        ),
        (
            "stopped while its first run stops",
            ControlChange::Stop { key: key("again") },
        ),
        (
            "its status then",
            ControlChange::TakePodStatus(stopped("id-10", 2, Some(PodRunState::Running))),
        ),
        (
            "its first run's end",
            ControlChange::TakePodStatus(stopped("id-10", 2, Some(PodRunState::Ended))),
        ),
        (
            "a pod",
            start("held", "id-11", spec("aa", RestartPolicy::Always)),
        ),
        ("stopped", ControlChange::Stop { key: key("held") }),
        (
            "its status, stopped at a generation ahead of the store",
            ControlChange::TakePodStatus(stopped("id-11", 3, Some(PodRunState::Ended))),
        ),
        (
            "a pod that its worker is still removing, as an earlier store asked",
            start("back", "id-12", spec("aa", RestartPolicy::Always)),
        ),
        (
            "its status, which asks for nothing more",
            ControlChange::TakePodStatus(PodStatus {
                desired_state: DesiredState::Removed.into(),
                ..status("id-12", 1, "id-12-spec", PodRunState::Ended)
            }),
        ),
        (
            "a pod that ends",
            start("done", "id-13", spec("aa", RestartPolicy::Never)),
        ),
        (
            "its end",
            ControlChange::TakePodStatus(status("id-13", 1, "id-13-spec", PodRunState::Ended)),
        ),
        (
            "its removal by its caller, with no stop",
            ControlChange::Remove {
                key: key("done"),
                by: Removal::Caller,
            },
        ),
        (
            "another pod",
            start("last", "id-8", spec("ff", RestartPolicy::Always)),
        ),
        (
            "its status at the last generation",
            ControlChange::TakePodStatus(status(
                "id-8",
                u64::MAX,
                "id-8-spec",
                PodRunState::Running,
            )),
        ),
        (
            "a restart at the last generation",
            ControlChange::Restart {
                key: key("last"),
                spec: None,
                spec_id: String::new(),
            },
        ),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
    }
    seen.push_str(&described(&state));
    assert_snapshot!(seen, @r#"
    a start: stored 2 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    two starts in one commit, the second: stored 0 writes: [AlreadyStarted { pod_id: "id-1" }]
    the runtime taken from the namespace's limits: stored 1 writes: [ConfigChanged]
    the start sent again: stored 0 writes: [AlreadyStarted { pod_id: "id-1" }]
    the start with a default written out: stored 0 writes: [AlreadyStarted { pod_id: "id-1" }]
    the same start by an operator: refused: the pod `shop.web` is there with another spec or manager: remove it first
    the runtime given back, and another default for memory: stored 1 writes: [ConfigChanged]
    the start sent again under that default: refused: the pod `shop.web` is there with another spec or manager: remove it first
    a start with another spec: refused: the pod `shop.web` is there with another spec or manager: remove it first
    a start in no namespace: refused: no namespace is named `none`
    a running status: stored 1 writes: [PodChanged { pod_id: "id-1" }]
    a removal while it runs: refused: the pod `shop.web` is to be running: stop it first
    a restart with a new spec: stored 3 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    a stop: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    a status of a generation ahead of the store: stored 2 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    a status of a pod not asked for: stored 0 writes: [SendPodRemoved { pod_id: "id-9" }]
    the retention sweep's removal of a pod not over: refused: the pod `shop.web` is not over
    a pod whose spec asks removal at its end: stored 2 writes: [SendPod { pod_id: "id-5" }, PodChanged { pod_id: "id-5" }]
    its end: stored 2 writes: [PodChanged { pod_id: "id-5" }, SendPodRemoved { pod_id: "id-5" }]
    a removal by its caller: stored 1 writes: [SendPodRemoved { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    a pod whose spec asks removal, restarted: stored 2 writes: [SendPod { pod_id: "id-10" }, PodChanged { pod_id: "id-10" }]
    its restart: stored 1 writes: [SendPod { pod_id: "id-10" }, PodChanged { pod_id: "id-10" }]
    stopped while its first run stops: stored 1 writes: [SendPod { pod_id: "id-10" }, PodChanged { pod_id: "id-10" }]
    its status then: stored 1 writes: [PodChanged { pod_id: "id-10" }]
    its first run's end: stored 2 writes: [PodChanged { pod_id: "id-10" }, SendPodRemoved { pod_id: "id-10" }]
    a pod: stored 2 writes: [SendPod { pod_id: "id-11" }, PodChanged { pod_id: "id-11" }]
    stopped: stored 1 writes: [SendPod { pod_id: "id-11" }, PodChanged { pod_id: "id-11" }]
    its status, stopped at a generation ahead of the store: stored 2 writes: [SendPod { pod_id: "id-11" }, PodChanged { pod_id: "id-11" }]
    a pod that its worker is still removing, as an earlier store asked: stored 2 writes: [SendPod { pod_id: "id-12" }, PodChanged { pod_id: "id-12" }]
    its status, which asks for nothing more: stored 1 writes: [PodChanged { pod_id: "id-12" }]
    a pod that ends: stored 2 writes: [SendPod { pod_id: "id-13" }, PodChanged { pod_id: "id-13" }]
    its end: stored 1 writes: [PodChanged { pod_id: "id-13" }]
    its removal by its caller, with no stop: stored 1 writes: [SendPodRemoved { pod_id: "id-13" }, PodChanged { pod_id: "id-13" }]
    another pod: stored 2 writes: [SendPod { pod_id: "id-8" }, PodChanged { pod_id: "id-8" }]
    its status at the last generation: stored 2 writes: [SendPod { pod_id: "id-8" }, PodChanged { pod_id: "id-8" }]
    a restart at the last generation: refused: the pod `shop.last` is at the last generation a pod has: stop it, remove it, and start it again
    namespace shop shop-id generation 1
    pod shop.again id-10 generation 2 Removed spec id-10-spec status Some((2, Some(Ended)))
    pod shop.back id-12 generation 1 Running spec id-12-spec status Some((1, Some(Ended)))
    pod shop.done id-13 generation 1 Removed spec id-13-spec status Some((1, Some(Ended)))
    pod shop.held id-11 generation 4 Stopped spec id-11-spec status Some((3, Some(Ended)))
    pod shop.job id-5 generation 1 Removed spec id-5-spec status Some((1, Some(Ended)))
    pod shop.last id-8 generation 18446744073709551615 Running spec id-8-spec status Some((18446744073709551615, Some(Running)))
    pod shop.web id-1 generation 6 Removed spec id-1-spec-2 status Some((5, Some(Ended)))
    "#);
    Ok(())
}

/// What a caller reads of a pod until its worker confirms what was asked. A
/// restarted pod reads as starting, and one asked to stop as it was, until its
/// worker says otherwise. A pod being removed keeps its records and its name,
/// takes no start, stop, or restart, holds its namespace, and is no longer the
/// retention sweep's, until its worker says that it is gone. That it is not
/// among all of its worker's statuses says nothing. A caller may remove a pod
/// that it stopped, or that is over, whatever the worker has reported.
///
/// What callers ask of a pod is shown and freed only once the worker confirms
/// it: a restart, a stop, and a removal, until which the pod's name and its
/// namespace stay held. A pod asked for again after its worker lost it is not
/// lost again before the worker reports it, and stays stopped where it was.
/// One that does not restart by itself is removed once it is lost.
#[test]
fn waits_for_the_worker_to_confirm() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    hand(
        &mut state,
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop")],
            ..Configuration::default()
        }),
    );
    let restart = |name: &str| ControlChange::Restart {
        key: key(name),
        spec: None,
        spec_id: String::new(),
    };
    let remove = |name: &str| ControlChange::Remove {
        key: key(name),
        by: Removal::Caller,
    };
    let gone = |pod_id: &str| ControlChange::TakeAbsence {
        pod_id: pod_id.to_owned(),
    };
    let ended = |generation| {
        ControlChange::TakePodStatus(status("id-1", generation, "id-1-spec", PodRunState::Ended))
    };
    for (label, change) in [
        (
            "a start",
            start("job", "id-1", spec("aa", RestartPolicy::Never)),
        ),
        ("its run's end", ended(1)),
        ("a restart", restart("job")),
        ("the status of the run before", ended(1)),
        ("the restart's end", ended(2)),
        (
            "a restart with a spec that restarts by itself",
            ControlChange::Restart {
                key: key("job"),
                spec: Some(spec("bb", RestartPolicy::Always)),
                spec_id: "id-1-spec-2".to_owned(),
            },
        ),
        ("the status again", ended(2)),
        ("another restart", restart("job")),
        ("a stop", ControlChange::Stop { key: key("job") }),
        (
            "both taken",
            ControlChange::TakePodStatus(PodStatus {
                desired_state: DesiredState::Stopped.into(),
                ..status("id-1", 4, "id-1-spec-2", PodRunState::Ended)
            }),
        ),
        ("another restart", restart("job")),
        (
            "its run",
            ControlChange::TakePodStatus(status("id-1", 5, "id-1-spec", PodRunState::Running)),
        ),
        ("a removal", remove("job")),
        ("a stop", ControlChange::Stop { key: key("job") }),
        ("the stop again", ControlChange::Stop { key: key("job") }),
        ("a removal", remove("job")),
        ("the removal again", remove("job")),
        ("a stop", ControlChange::Stop { key: key("job") }),
        ("a restart", restart("job")),
        (
            "a start under the name",
            start("job", "id-2", spec("aa", RestartPolicy::Never)),
        ),
        (
            "its namespace's removal",
            ControlChange::Configure(Configuration {
                removed_namespaces: vec!["shop".to_owned()],
                ..Configuration::default()
            }),
        ),
        ("a status sent before the removal came", ended(5)),
        (
            "all statuses, with none of it",
            ControlChange::TakeAllStatuses(AllStatuses {
                worker: None,
                namespaces: Vec::new(),
                pods: Vec::new(),
            }),
        ),
        ("the worker's word that it is gone", gone("id-1")),
        (
            "a start under the name",
            start("job", "id-2", spec("aa", RestartPolicy::Always)),
        ),
        ("its absence at the next full sync", gone("id-2")),
        (
            "its status",
            ControlChange::TakePodStatus(status("id-2", 1, "id-2-spec", PodRunState::Running)),
        ),
        ("its loss", gone("id-2")),
        ("a stop", ControlChange::Stop { key: key("job") }),
        ("its absence at the next full sync", gone("id-2")),
        (
            "its status",
            ControlChange::TakePodStatus(stopped("id-2", 1, None)),
        ),
        ("a removal", remove("job")),
        ("the worker's word that it is gone", gone("id-2")),
        (
            "a start",
            start("job", "id-3", spec("aa", RestartPolicy::Never)),
        ),
        (
            "its status",
            ControlChange::TakePodStatus(status("id-3", 1, "id-3-spec", PodRunState::Running)),
        ),
        ("its loss", gone("id-3")),
    ] {
        writeln!(seen, "{label}: {}", hand(&mut state, change))?;
        if let Some(pod) = state.pod(&key("job")) {
            let status = state.status(&pod.id);
            let restart = state
                .spec(&pod.spec_id)
                .map_or(RestartPolicy::Unspecified, PodSpec::restart);
            writeln!(
                seen,
                "  {:?} at generation {}, swept {}, spec {}",
                phase(pod, restart, status),
                pod.generation,
                next_removal(&state).is_some(),
                pod.spec_id
            )?;
        }
    }
    assert_snapshot!(seen, @r#"
    a start: stored 2 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 1, swept false, spec id-1-spec
    its run's end: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      Ended at generation 1, swept true, spec id-1-spec
    a restart: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 2, swept false, spec id-1-spec
    the status of the run before: stored 0 writes: []
      Starting at generation 2, swept false, spec id-1-spec
    the restart's end: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      Ended at generation 2, swept true, spec id-1-spec
    a restart with a spec that restarts by itself: stored 3 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 3, swept false, spec id-1-spec-2
    the status again: stored 0 writes: []
      Starting at generation 3, swept false, spec id-1-spec-2
    another restart: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 4, swept false, spec id-1-spec-2
    a stop: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 4, swept false, spec id-1-spec-2
    both taken: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      Stopped at generation 4, swept false, spec id-1-spec-2
    another restart: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Starting at generation 5, swept false, spec id-1-spec-2
    its run: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      Running at generation 5, swept false, spec id-1-spec-2
    a removal: refused: the pod `shop.job` is to be running: stop it first
      Running at generation 5, swept false, spec id-1-spec-2
    a stop: stored 1 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Running at generation 5, swept false, spec id-1-spec-2
    the stop again: stored 0 writes: []
      Running at generation 5, swept false, spec id-1-spec-2
    a removal: stored 1 writes: [SendPodRemoved { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
      Removing at generation 5, swept false, spec id-1-spec-2
    the removal again: stored 0 writes: []
      Removing at generation 5, swept false, spec id-1-spec-2
    a stop: refused: the pod `shop.job` is being removed
      Removing at generation 5, swept false, spec id-1-spec-2
    a restart: refused: the pod `shop.job` is being removed
      Removing at generation 5, swept false, spec id-1-spec-2
    a start under the name: refused: the pod `shop.job` is being removed
      Removing at generation 5, swept false, spec id-1-spec-2
    its namespace's removal: refused: the namespace `shop` holds pods: it can be removed once they are gone
      Removing at generation 5, swept false, spec id-1-spec-2
    a status sent before the removal came: stored 1 writes: [PodChanged { pod_id: "id-1" }]
      Removing at generation 5, swept false, spec id-1-spec-2
    all statuses, with none of it: stored 0 writes: []
      Removing at generation 5, swept false, spec id-1-spec-2
    the worker's word that it is gone: stored 3 writes: [PodRemoved { pod_id: "id-1", status: Some(PodStatus { pod_id: "id-1", generation: 5, desired_state: Running, spec_id: "id-1-spec", run: Some(PodRun { number: 7, pod_id: "id-1", generation: 5, spec_id: "id-1-spec", state: Ended, began_at: None, running_at: None, ended_at: Some(Timestamp { seconds: 100, nanos: 0 }), end_reason: "", end_message: "", netshim_wire_format: None, address: None, containers: [], id_block: None }), relay_failure: "", waiting_until: None }), lost: false }]
    a start under the name: stored 2 writes: [SendPod { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }]
      Starting at generation 1, swept false, spec id-2-spec
    its absence at the next full sync: stored 0 writes: []
      Starting at generation 1, swept false, spec id-2-spec
    its status: stored 1 writes: [PodChanged { pod_id: "id-2" }]
      Running at generation 1, swept false, spec id-2-spec
    its loss: stored 1 writes: [SendPod { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }]
      Starting at generation 1, swept false, spec id-2-spec
    a stop: stored 1 writes: [SendPod { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }]
      Starting at generation 1, swept false, spec id-2-spec
    its absence at the next full sync: stored 0 writes: []
      Starting at generation 1, swept false, spec id-2-spec
    its status: stored 1 writes: [PodChanged { pod_id: "id-2" }]
      Stopped at generation 1, swept false, spec id-2-spec
    a removal: stored 1 writes: [SendPodRemoved { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }]
      Removing at generation 1, swept false, spec id-2-spec
    the worker's word that it is gone: stored 3 writes: [PodRemoved { pod_id: "id-2", status: Some(PodStatus { pod_id: "id-2", generation: 1, desired_state: Stopped, spec_id: "id-2-spec", run: None, relay_failure: "", waiting_until: None }), lost: false }]
    a start: stored 2 writes: [SendPod { pod_id: "id-3" }, PodChanged { pod_id: "id-3" }]
      Starting at generation 1, swept false, spec id-3-spec
    its status: stored 1 writes: [PodChanged { pod_id: "id-3" }]
      Running at generation 1, swept false, spec id-3-spec
    its loss: stored 3 writes: [PodRemoved { pod_id: "id-3", status: Some(PodStatus { pod_id: "id-3", generation: 1, desired_state: Running, spec_id: "id-3-spec", run: Some(PodRun { number: 7, pod_id: "id-3", generation: 1, spec_id: "id-3-spec", state: Running, began_at: None, running_at: None, ended_at: None, end_reason: "", end_message: "", netshim_wire_format: None, address: None, containers: [], id_block: None }), relay_failure: "", waiting_until: None }), lost: true }]
    "#);
    Ok(())
}

/// All of a worker's statuses, as one change: each taken, and the one rule
/// applied to each pod that is not among them. One it never reported is
/// still asked for, and one that restarts by itself is asked for again, to run
/// or to be stopped. Any other is removed, also where the worker never reported
/// its restart. What a worker should have, and each pod's phase, follow, and a
/// pod asked for again is sent the spec filled in at its start, whatever the
/// limits are now.
#[test]
fn follows_the_rule_for_what_a_worker_lost() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    writeln!(
        seen,
        "an empty control role asks for: {:?}",
        desired_pods(&state)
    )?;
    hand(
        &mut state,
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop")],
            ..Configuration::default()
        }),
    );
    let mut raised = namespace("shop");
    if let Some(limits) = &mut raised.tenant_limits {
        limits.memory_bytes = Some(2 << 30);
    }
    for change in [
        start("never-reported", "id-1", spec("aa", RestartPolicy::Never)),
        start("always", "id-2", spec("aa", RestartPolicy::Always)),
        start("stopped", "id-3", spec("aa", RestartPolicy::Always)),
        start("never", "id-4", spec("aa", RestartPolicy::Never)),
        start("restarted", "id-5", spec("aa", RestartPolicy::Never)),
        start("listed", "id-8", spec("aa", RestartPolicy::Always)),
        ControlChange::Stop {
            key: key("stopped"),
        },
        ControlChange::TakePodStatus(status("id-2", 1, "id-2-spec", PodRunState::Running)),
        ControlChange::TakePodStatus(status("id-3", 1, "id-3-spec", PodRunState::Running)),
        ControlChange::TakePodStatus(status("id-4", 1, "id-4-spec", PodRunState::Running)),
        ControlChange::TakePodStatus(status("id-5", 1, "id-5-spec", PodRunState::Ended)),
        ControlChange::Restart {
            key: key("restarted"),
            spec: None,
            spec_id: String::new(),
        },
        ControlChange::TakePodStatus(status("id-8", 1, "id-8-spec", PodRunState::Starting)),
        ControlChange::Configure(Configuration {
            namespaces: vec![raised],
            ..Configuration::default()
        }),
    ] {
        hand(&mut state, change);
    }
    writeln!(
        seen,
        "all statuses: {}",
        hand(
            &mut state,
            ControlChange::TakeAllStatuses(AllStatuses {
                worker: None,
                namespaces: Vec::new(),
                pods: vec![status("id-8", 1, "id-8-spec", PodRunState::Running)],
            })
        )
    )?;
    for desired in desired_pods(&state) {
        writeln!(
            seen,
            "asks for {}, with a spec of memory {:?}",
            desired.pod.name,
            desired.spec.map(|spec| spec
                .resources
                .and_then(|resources| resources.memory_limit_bytes))
        )?;
    }
    for pod in state.pods().values() {
        let restart = state
            .spec(&pod.spec_id)
            .map_or(RestartPolicy::Unspecified, PodSpec::restart);
        writeln!(
            seen,
            "{} is {:?}",
            pod.name,
            phase(pod, restart, state.status(&pod.id))
        )?;
    }
    seen.push_str(&described(&state));
    assert_snapshot!(seen, @r#"
    an empty control role asks for: []
    all statuses: stored 9 writes: [PodChanged { pod_id: "id-8" }, SendPod { pod_id: "id-2" }, PodChanged { pod_id: "id-2" }, PodRemoved { pod_id: "id-4", status: Some(PodStatus { pod_id: "id-4", generation: 1, desired_state: Running, spec_id: "id-4-spec", run: Some(PodRun { number: 7, pod_id: "id-4", generation: 1, spec_id: "id-4-spec", state: Running, began_at: None, running_at: None, ended_at: None, end_reason: "", end_message: "", netshim_wire_format: None, address: None, containers: [], id_block: None }), relay_failure: "", waiting_until: None }), lost: true }, PodRemoved { pod_id: "id-5", status: Some(PodStatus { pod_id: "id-5", generation: 1, desired_state: Running, spec_id: "id-5-spec", run: Some(PodRun { number: 7, pod_id: "id-5", generation: 1, spec_id: "id-5-spec", state: Ended, began_at: None, running_at: None, ended_at: Some(Timestamp { seconds: 100, nanos: 0 }), end_reason: "", end_message: "", netshim_wire_format: None, address: None, containers: [], id_block: None }), relay_failure: "", waiting_until: None }), lost: true }, SendPod { pod_id: "id-3" }, PodChanged { pod_id: "id-3" }]
    asks for always, with a spec of memory Some(Some(1073741824))
    asks for listed, with a spec of memory None
    asks for never-reported, with a spec of memory Some(Some(1073741824))
    asks for stopped, with a spec of memory Some(Some(1073741824))
    always is Starting
    listed is Running
    never-reported is Starting
    stopped is Starting
    namespace shop shop-id generation 1
    pod shop.always id-2 generation 1 Running spec id-2-spec status None
    pod shop.listed id-8 generation 1 Running spec id-8-spec status Some((1, Some(Running)))
    pod shop.never-reported id-1 generation 1 Running spec id-1-spec status None
    pod shop.stopped id-3 generation 1 Stopped spec id-3-spec status None
    "#);
    Ok(())
}

/// A start whose spec the relay API refuses is refused, since the control role
/// builds the message of a spec it accepts, as the worker will: a
/// container of netshim's name, two of one name, a listener or caller left
/// unset, and an upstream or egress proxy that leads to the pod itself or to
/// no pod. A restart with another spec is held to the same rules, and to the
/// limits of a tenant's.
#[test]
fn refuses_a_pod_that_the_relay_api_refuses() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    hand(
        &mut state,
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop")],
            ..Configuration::default()
        }),
    );
    let base = spec("aa", RestartPolicy::Never);
    let changed = |change: &dyn Fn(&mut PodSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    let listener = |callers: Vec<Caller>| Listener {
        name: "web".to_owned(),
        form: Some(listener::Form::Port(8080)),
        callers,
    };
    let caller = |pod: &str| Caller {
        manager: Manager::Tenant.into(),
        who: Some(caller::Who::Pod(pod.to_owned())),
    };
    let upstream = |to: Option<upstream::To>| Upstream {
        name: "api".to_owned(),
        to,
        file: None,
    };
    for (label, spec) in [
        (
            "two containers with one name",
            changed(&|spec| spec.containers.push(spec.containers[0].clone())),
        ),
        (
            "netshim's name",
            changed(&|spec| spec.containers[0].name = "netshim".to_owned()),
        ),
        (
            "a listener and an upstream with one name",
            changed(&|spec| {
                spec.listeners = vec![listener(Vec::new())];
                spec.upstreams = vec![Upstream {
                    name: "web".to_owned(),
                    ..upstream(Some(upstream::To::ListenersNamed("web".to_owned())))
                }];
            }),
        ),
        (
            "a listener at a port past the last",
            changed(&|spec| {
                spec.listeners = vec![Listener {
                    form: Some(listener::Form::Port(70_000)),
                    ..listener(Vec::new())
                }];
            }),
        ),
        (
            "a listener with no form",
            changed(&|spec| {
                spec.listeners = vec![Listener {
                    form: None,
                    ..listener(Vec::new())
                }];
            }),
        ),
        (
            "a caller with no manager",
            changed(&|spec| {
                spec.listeners = vec![listener(vec![Caller {
                    manager: 0,
                    ..caller("client")
                }])];
            }),
        ),
        (
            "a caller that names no pod",
            changed(&|spec| {
                spec.listeners = vec![listener(vec![Caller {
                    who: None,
                    ..caller("client")
                }])];
            }),
        ),
        (
            "a caller listed twice",
            changed(&|spec| {
                spec.listeners = vec![listener(vec![caller("client"), caller("client")])]
            }),
        ),
        (
            "an upstream with no destination",
            changed(&|spec| spec.upstreams = vec![upstream(None)]),
        ),
        (
            "an upstream to no socket",
            changed(&|spec| {
                spec.upstreams = vec![upstream(Some(upstream::To::NamespaceSocket(0)))];
            }),
        ),
        (
            "an upstream to the pod itself",
            changed(&|spec| {
                spec.upstreams = vec![upstream(Some(upstream::To::PodListener(PodListener {
                    pod: "api".to_owned(),
                    listener: "web".to_owned(),
                })))];
            }),
        ),
        (
            "an egress proxy whose pod is no name",
            changed(&|spec| {
                spec.egress_proxy = Some(PodListener {
                    pod: "Not A Name".to_owned(),
                    listener: "proxy".to_owned(),
                });
            }),
        ),
    ] {
        let start = ControlChange::Start(Start {
            key: key("api"),
            manager: Manager::Operator,
            spec,
            pod_id: "id-api".to_owned(),
            spec_id: "id-api-spec".to_owned(),
            now: at(1),
        });
        writeln!(seen, "{label}: {}", hand(&mut state.clone(), start))?;
    }
    hand(&mut state, start("web", "id-1", base.clone()));
    for (label, spec) in [
        (
            "a restart with two listeners of one name",
            changed(&|spec| spec.listeners = vec![listener(Vec::new()), listener(Vec::new())]),
        ),
        (
            "a tenant's restart as the host's users",
            changed(&|spec| spec.host_users = true),
        ),
    ] {
        let restart = ControlChange::Restart {
            key: key("web"),
            spec: Some(spec),
            spec_id: "id-1-spec-2".to_owned(),
        };
        writeln!(seen, "{label}: {}", hand(&mut state.clone(), restart))?;
    }
    assert_snapshot!(seen, @"
    two containers with one name: refused: what the relay is told of the pod `shop.api` could not be made: `containers` holds `app` twice
    netshim's name: refused: the spec is refused: `containers[netshim].name`: the name is reserved for Pamir's own use
    a listener and an upstream with one name: refused: what the relay is told of the pod `shop.api` could not be made: `listeners and upstreams` holds `web` twice
    a listener at a port past the last: refused: what the relay is told of the pod `shop.api` could not be made: `listeners.port`: 70000 is no port
    a listener with no form: refused: what the relay is told of the pod `shop.api` could not be made: `listeners.form`: the listener `web` names no form
    a caller with no manager: refused: what the relay is told of the pod `shop.api` could not be made: `manager`: it is not given
    a caller that names no pod: refused: what the relay is told of the pod `shop.api` could not be made: `callers.who`: a caller list's entry names no pod
    a caller listed twice: refused: what the relay is told of the pod `shop.api` could not be made: `callers` holds `the tenant pod client` twice
    an upstream with no destination: refused: what the relay is told of the pod `shop.api` could not be made: `upstreams.to`: the upstream `api` names no destination
    an upstream to no socket: refused: what the relay is told of the pod `shop.api` could not be made: `upstreams.namespace_socket`: 0 is no namespace's socket
    an upstream to the pod itself: refused: what the relay is told of the pod `shop.api` could not be made: a pod's egress proxy or upstream leads to the pod itself
    an egress proxy whose pod is no name: refused: what the relay is told of the pod `shop.api` could not be made: `pod_listener.pod`: `Not A Name`: a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    a restart with two listeners of one name: refused: what the relay is told of the pod `shop.web` could not be made: `listeners` holds `web` twice
    a tenant's restart as the host's users: refused: the spec is refused: `host_users`: only an operator pod may set it
    ");
    Ok(())
}

/// A tenant pod's spec held to its namespace's limits, field by field, and an
/// operator pod's not, with two mounts at one path, a value left unset, and
/// a spec past the limits every pod keeps refused for both: more callers
/// than are taken, an environment entry or a container's command, arguments,
/// and environment past what exec takes, and a spec past its own limit. A
/// root size of 0 is no limit, in a spec as in a namespace's limits. The
/// defaults are filled into a spec and the worker's config.
#[test]
fn holds_specs_to_their_limits() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut shop = namespace("shop");
    if let Some(config) = &mut shop.namespace_config {
        config.host_path_prefixes = vec!["/srv/shop".to_owned()];
    }
    if let Some(limits) = &mut shop.tenant_limits {
        limits.scratch_size_bytes = Some(1 << 20);
        limits.swap_bytes = Some(1 << 30);
        limits.gvisor_root_size_bytes = Some(1 << 30);
    }
    let mut unlimited = shop.clone();
    if let Some(limits) = &mut unlimited.tenant_limits {
        limits.gvisor_root_size_bytes = Some(0);
    }
    let base = spec("aa", RestartPolicy::Never);
    let changed = |change: fn(&mut PodSpec)| {
        let mut spec = base.clone();
        change(&mut spec);
        spec
    };
    for (label, spec) in [
        ("as it is", base.clone()),
        (
            "two mounts at one path",
            changed(|spec| {
                let scratch = Mount {
                    destination: "/tmp".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::Scratch(Scratch { size_bytes: 1 })),
                };
                spec.containers[0].mounts = vec![scratch.clone(), scratch];
            }),
        ),
        ("an id", changed(|spec| spec.id = "x".to_owned())),
        ("no restart", changed(|spec| spec.restart = 0)),
        ("no container", changed(|spec| spec.containers.clear())),
        (
            "another runtime",
            changed(|spec| spec.runtime = "runc".to_owned()),
        ),
        (
            "the internet",
            changed(|spec| spec.network = NetworkMode::Internet.into()),
        ),
        ("the host's users", changed(|spec| spec.host_users = true)),
        ("the host's processes", changed(|spec| spec.host_pid = true)),
        (
            "no seccomp filter",
            changed(|spec| spec.containers[0].seccomp_unconfined = true),
        ),
        (
            "privilege gained as it runs",
            changed(|spec| spec.containers[0].allow_privilege_escalation = true),
        ),
        (
            "too much swap",
            changed(|spec| {
                spec.resources = Some(PodResources {
                    swap_limit_bytes: Some(1 << 31),
                    ..Default::default()
                });
            }),
        ),
        (
            "privilege",
            changed(|spec| spec.containers[0].privileged = true),
        ),
        (
            "a capability",
            changed(|spec| spec.containers[0].added_capabilities = vec!["NET_ADMIN".to_owned()]),
        ),
        (
            "too much memory",
            changed(|spec| {
                spec.resources = Some(PodResources {
                    memory_limit_bytes: Some(1 << 31),
                    ..Default::default()
                });
            }),
        ),
        (
            "a host path that climbs out of the prefixes",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/../../etc".to_owned(),
                        propagation: 0,
                    })),
                }];
            }),
        ),
        (
            "propagation both ways, unprivileged",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: MountPropagation::Both.into(),
                    })),
                }];
            }),
        ),
        (
            "propagation both ways, without the host's users",
            changed(|spec| {
                spec.runtime = "runc".to_owned();
                spec.host_users = false;
                spec.containers[0].privileged = true;
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: MountPropagation::Both.into(),
                    })),
                }];
            }),
        ),
        (
            "propagation both ways, without privilege",
            changed(|spec| {
                spec.runtime = "runc".to_owned();
                spec.host_users = true;
                spec.containers[0].privileged = false;
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: MountPropagation::Both.into(),
                    })),
                }];
            }),
        ),
        (
            "propagation both ways, under gVisor",
            changed(|spec| {
                spec.runtime = "runsc".to_owned();
                spec.host_users = true;
                spec.containers[0].privileged = true;
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: MountPropagation::Both.into(),
                    })),
                }];
            }),
        ),
        (
            "propagation both ways, as mountd has it",
            changed(|spec| {
                spec.runtime = "runc".to_owned();
                spec.host_users = true;
                spec.containers[0].privileged = true;
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: MountPropagation::Both.into(),
                    })),
                }];
            }),
        ),
        (
            "a label with a quote",
            changed(|spec| {
                spec.labels = [("role".to_owned(), "a\"b".to_owned())].into();
            }),
        ),
        (
            "more callers than are taken",
            changed(|spec| {
                spec.listeners = vec![Listener {
                    name: "web".to_owned(),
                    form: Some(listener::Form::Port(8080)),
                    callers: (0..1025)
                        .map(|number| Caller {
                            manager: Manager::Tenant.into(),
                            who: Some(caller::Who::Pod(format!("client-{number}"))),
                        })
                        .collect(),
                }];
            }),
        ),
        (
            "an environment entry past what exec takes",
            changed(|spec| {
                spec.containers[0]
                    .environment
                    .insert("LARGE".to_owned(), "x".repeat(128 * 1024));
            }),
        ),
        (
            "a container's exec past what exec takes",
            changed(|spec| {
                spec.containers[0].environment = (0..9)
                    .map(|number| (format!("LARGE_{number}"), "x".repeat(120 * 1024)))
                    .collect();
            }),
        ),
        (
            "a spec past its limit",
            changed(|spec| {
                let large = spec.containers[0].clone();
                spec.containers = (0..5)
                    .map(|number| Container {
                        name: format!("app-{number}"),
                        environment: (0..7)
                            .map(|entry| (format!("LARGE_{entry}"), "x".repeat(120 * 1024)))
                            .collect(),
                        ..large.clone()
                    })
                    .collect();
            }),
        ),
        (
            "an image by its tag",
            changed(|spec| spec.containers[0].image = "nginx:latest".to_owned()),
        ),
        ("no runtime", changed(|spec| spec.runtime.clear())),
        (
            "a user past a pod's ids",
            changed(|spec| {
                spec.containers[0].user = Some(ContainerUser {
                    uid: Some(0),
                    gid: Some(70_000),
                });
            }),
        ),
        (
            "that user, as one of the host's",
            changed(|spec| {
                spec.host_users = true;
                spec.containers[0].user = Some(ContainerUser {
                    uid: Some(0),
                    gid: Some(70_000),
                });
            }),
        ),
        (
            "a socket's file with a mode past the permissions",
            changed(|spec| {
                spec.upstreams = vec![Upstream {
                    name: "api".to_owned(),
                    to: Some(upstream::To::ListenersNamed("api".to_owned())),
                    file: Some(SocketFile {
                        uid: 0,
                        gid: 0,
                        mode: Some(0o4777),
                    }),
                }];
            }),
        ),
        (
            "a socket's file with a mode of 0",
            changed(|spec| {
                spec.upstreams = vec![Upstream {
                    name: "api".to_owned(),
                    to: Some(upstream::To::ListenersNamed("api".to_owned())),
                    file: Some(SocketFile {
                        uid: 0,
                        gid: 0,
                        mode: Some(0),
                    }),
                }];
            }),
        ),
        (
            "a soft limit on files above the hard one",
            changed(|spec| {
                spec.containers[0].file_limit = Some(FileLimit { soft: 2, hard: 1 });
            }),
        ),
        (
            "a NUL in an argument",
            changed(|spec| spec.containers[0].arguments = vec!["a\0b".to_owned()]),
        ),
        (
            "a variable whose name holds `=`",
            changed(|spec| {
                spec.containers[0].environment = [("A=B".to_owned(), "c".to_owned())].into();
            }),
        ),
        (
            "a mount at a relative path",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "data/../x".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::Scratch(Scratch { size_bytes: 1 })),
                }];
            }),
        ),
        (
            "a relative working directory",
            changed(|spec| spec.containers[0].working_directory = "app".to_owned()),
        ),
        (
            "removal at the end of a pod that restarts by itself",
            changed(|spec| {
                spec.auto_remove = true;
                spec.restart = RestartPolicy::Always.into();
            }),
        ),
        (
            "a time to exit below zero",
            changed(|spec| {
                spec.stop_grace_period = Some(Duration {
                    seconds: -1,
                    nanos: 0,
                });
            }),
        ),
        (
            "a mount with no source",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: None,
                }];
            }),
        ),
        (
            "a host path outside the prefixes",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shopping".to_owned(),
                        propagation: 0,
                    })),
                }];
            }),
        ),
        (
            "a host path inside them",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: 0,
                    })),
                }];
            }),
        ),
        (
            "too much scratch",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/tmp".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::Scratch(Scratch {
                        size_bytes: 1 << 21,
                    })),
                }];
            }),
        ),
        (
            "too large a root",
            changed(|spec| spec.containers[0].root_size_bytes = Some(1 << 31)),
        ),
        (
            "a root with no limit",
            changed(|spec| spec.containers[0].root_size_bytes = Some(0)),
        ),
        (
            "scratch of no size",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/tmp".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::Scratch(Scratch { size_bytes: 0 })),
                }];
            }),
        ),
        (
            "a mount over the pod's directory",
            changed(|spec| {
                spec.containers[0].mounts_pod_directory = true;
                spec.containers[0].mounts = vec![Mount {
                    destination: "/run/pod".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::Scratch(Scratch { size_bytes: 1 })),
                }];
            }),
        ),
        (
            "no memory",
            changed(|spec| {
                spec.resources = Some(PodResources {
                    memory_limit_bytes: Some(0),
                    ..Default::default()
                });
            }),
        ),
        (
            "a network mode Pamir does not know",
            changed(|spec| spec.network = 9),
        ),
        (
            "a propagation Pamir does not know",
            changed(|spec| {
                spec.containers[0].mounts = vec![Mount {
                    destination: "/data".to_owned(),
                    read_only: false,
                    source: Some(mount::Source::HostPath(HostPath {
                        path: "/srv/shop/data".to_owned(),
                        propagation: 9,
                    })),
                }];
            }),
        ),
    ] {
        let tenant = check_spec(&spec, Manager::Tenant, &shop);
        let operator = check_spec(&spec, Manager::Operator, &shop);
        writeln!(
            seen,
            "{label}: tenant {}, operator {}",
            tenant.map_or_else(|refusal| refusal.to_string(), |()| "passed".to_owned()),
            operator.map_or_else(|refusal| refusal.to_string(), |()| "passed".to_owned())
        )?;
    }
    writeln!(
        seen,
        "no manager: {}",
        check_spec(&base, Manager::Unspecified, &shop)
            .map_or_else(|refusal| refusal.to_string(), |()| "passed".to_owned())
    )?;
    for size in [0, 1 << 31] {
        let mut spec = base.clone();
        spec.containers[0].root_size_bytes = Some(size);
        writeln!(
            seen,
            "a root of {size} where the namespace's limit is 0: {:?}",
            check_spec(&spec, Manager::Tenant, &unlimited)
        )?;
    }
    writeln!(seen, "filled: {:?}", fill_spec(&base, &shop))?;
    let upstream = |file| Upstream {
        name: "api".to_owned(),
        to: Some(upstream::To::ListenersNamed("api".to_owned())),
        file,
    };
    let sockets = PodSpec {
        upstreams: vec![
            upstream(None),
            upstream(Some(SocketFile {
                uid: 7,
                gid: 8,
                mode: None,
            })),
        ],
        ..base.clone()
    };
    writeln!(
        seen,
        "socket files filled: {:?}",
        fill_spec(&sockets, &shop)
            .upstreams
            .iter()
            .map(|upstream| upstream.file)
            .collect::<Vec<_>>()
    )?;
    writeln!(
        seen,
        "worker config filled: {:?}",
        fill_worker_config(&WorkerConfig::default())
    )?;
    assert_snapshot!(seen, @r#"
    as it is: tenant passed, operator passed
    two mounts at one path: tenant `containers[app].mounts.destination`: two mounts are at `/tmp`, operator `containers[app].mounts.destination`: two mounts are at `/tmp`
    an id: tenant `id`: Pamir sets it, operator `id`: Pamir sets it
    no restart: tenant `restart`: a spec must set it, operator `restart`: a spec must set it
    no container: tenant `containers`: a pod has at least one container, operator `containers`: a pod has at least one container
    another runtime: tenant `runtime`: the namespace's limits do not allow it, operator passed
    the internet: tenant `network`: the namespace's limits do not allow it, operator passed
    the host's users: tenant `host_users`: only an operator pod may set it, operator passed
    the host's processes: tenant `host_pid`: only an operator pod may set it, operator passed
    no seccomp filter: tenant `containers[app].seccomp_unconfined`: only an operator pod may set it, operator passed
    privilege gained as it runs: tenant `containers[app].allow_privilege_escalation`: only an operator pod may set it, operator passed
    too much swap: tenant `resources.swap_limit_bytes`: 2147483648 is past the namespace's limit of 1073741824, operator passed
    privilege: tenant `containers[app].privileged`: only an operator pod may set it, operator passed
    a capability: tenant `containers[app].added_capabilities`: the namespace's limits do not allow `NET_ADMIN`, operator passed
    too much memory: tenant `resources.memory_limit_bytes`: 2147483648 is past the namespace's limit of 1073741824, operator passed
    a host path that climbs out of the prefixes: tenant `containers[app].mounts.host_path.path`: `/srv/shop/../../etc`: a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`, operator `containers[app].mounts.host_path.path`: `/srv/shop/../../etc`: a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`
    propagation both ways, unprivileged: tenant `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor, operator `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor
    propagation both ways, without the host's users: tenant `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor, operator `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor
    propagation both ways, without privilege: tenant `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor, operator `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor
    propagation both ways, under gVisor: tenant `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor, operator `containers[app].mounts.host_path.propagation`: both ways takes a privileged container, in a pod that sets `host_users` and does not run under gVisor
    propagation both ways, as mountd has it: tenant `host_users`: only an operator pod may set it, operator passed
    a label with a quote: tenant `labels[role]`: a label's key and value hold letters, digits, `-`, `_`, and `.`, and begin and end with a letter or a digit, operator `labels[role]`: a label's key and value hold letters, digits, `-`, `_`, and `.`, and begin and end with a letter or a digit
    more callers than are taken: tenant `listeners.callers`: it holds 1025 items, and at most 1024 are taken, operator `listeners.callers`: it holds 1025 items, and at most 1024 are taken
    an environment entry past what exec takes: tenant `containers[app].environment`: it is 131078 bytes, and at most 131072 are taken, operator `containers[app].environment`: it is 131078 bytes, and at most 131072 are taken
    a container's exec past what exec takes: tenant `containers[app].command, arguments, and environment`: it is 1105992 bytes, and at most 1048576 are taken, operator `containers[app].command, arguments, and environment`: it is 1105992 bytes, and at most 1048576 are taken
    a spec past its limit: tenant `spec`: it is 4301824 bytes, and at most 4194304 are taken, operator `spec`: it is 4301824 bytes, and at most 4194304 are taken
    an image by its tag: tenant `containers[app].image`: `nginx:latest` is not a digest, `sha256:` and 64 lowercase hexadecimal digits, operator `containers[app].image`: `nginx:latest` is not a digest, `sha256:` and 64 lowercase hexadecimal digits
    no runtime: tenant `runtime`: a spec must set it, operator `runtime`: a spec must set it
    a user past a pod's ids: tenant `containers[app].user.gid`: it is 70000, and at most 65535 is taken, operator `containers[app].user.gid`: it is 70000, and at most 65535 is taken
    that user, as one of the host's: tenant `host_users`: only an operator pod may set it, operator passed
    a socket's file with a mode past the permissions: tenant `upstreams[api].file.mode`: 4777 has more than the permission bits, 777, operator `upstreams[api].file.mode`: 4777 has more than the permission bits, 777
    a socket's file with a mode of 0: tenant `upstreams[api].file.mode`: a mode of 0 lets no user but root connect, operator `upstreams[api].file.mode`: a mode of 0 lets no user but root connect
    a soft limit on files above the hard one: tenant `containers[app].file_limit`: its soft limit, 2, is above its hard limit, 1, operator `containers[app].file_limit`: its soft limit, 2, is above its hard limit, 1
    a NUL in an argument: tenant `containers[app].command, arguments, and environment`: a string of them holds a NUL, operator `containers[app].command, arguments, and environment`: a string of them holds a NUL
    a variable whose name holds `=`: tenant `containers[app].environment`: `A=B` is not a variable's name, which is not empty and holds no `=`, operator `containers[app].environment`: `A=B` is not a variable's name, which is not empty and holds no `=`
    a mount at a relative path: tenant `containers[app].mounts.destination`: `data/../x` is not an absolute path with no part that is empty, `.`, or `..`, and no NUL, operator `containers[app].mounts.destination`: `data/../x` is not an absolute path with no part that is empty, `.`, or `..`, and no NUL
    a relative working directory: tenant `containers[app].working_directory`: `app` is not an absolute path with no part that is empty, `.`, or `..`, and no NUL, operator `containers[app].working_directory`: `app` is not an absolute path with no part that is empty, `.`, or `..`, and no NUL
    removal at the end of a pod that restarts by itself: tenant `auto_remove`: a pod whose `restart` is always has no end at which to remove it, operator `auto_remove`: a pod whose `restart` is always has no end at which to remove it
    a time to exit below zero: tenant `stop_grace_period`: it is -1 s and 0 ns, and a duration is from 0 to 315576000000 s, with fewer than 1,000,000,000 ns, operator `stop_grace_period`: it is -1 s and 0 ns, and a duration is from 0 to 315576000000 s, with fewer than 1,000,000,000 ns
    a mount with no source: tenant `containers[app].mounts.source`: a mount must name its source, operator `containers[app].mounts.source`: a mount must name its source
    a host path outside the prefixes: tenant `containers[app].mounts.host_path.path`: `/srv/shopping` is under none of the namespace's host path prefixes, operator passed
    a host path inside them: tenant passed, operator passed
    too much scratch: tenant `containers[app].mounts.scratch.size_bytes`: 2097152 is past the namespace's limit of 1048576, operator passed
    too large a root: tenant `containers[app].root_size_bytes`: 2147483648 is past the namespace's limit of 1073741824, operator passed
    a root with no limit: tenant `containers[app].root_size_bytes`: 0 is no limit, and the namespace's limit is 1073741824, operator passed
    scratch of no size: tenant `containers[app].mounts.scratch.size_bytes`: it is 0, and at least 1 is taken, operator `containers[app].mounts.scratch.size_bytes`: it is 0, and at least 1 is taken
    a mount over the pod's directory: tenant `containers[app].mounts.destination`: `mounts_pod_directory` already mounts the pod's directory at `/run/pod`, operator `containers[app].mounts.destination`: `mounts_pod_directory` already mounts the pod's directory at `/run/pod`
    no memory: tenant `resources.memory_limit_bytes`: it is 0, and at least 1 is taken, operator `resources.memory_limit_bytes`: it is 0, and at least 1 is taken
    a network mode Pamir does not know: tenant `network`: 9 is no network mode, operator `network`: 9 is no network mode
    a propagation Pamir does not know: tenant `containers[app].mounts.host_path.propagation`: 9 is no propagation, operator `containers[app].mounts.host_path.propagation`: 9 is no propagation
    no manager: `manager`: Pamir sets it, and it is not set
    a root of 0 where the namespace's limit is 0: Ok(())
    a root of 2147483648 where the namespace's limit is 0: Ok(())
    filled: PodSpec { id: "", pod_id: "", labels: {}, runtime: "runsc", network: None, egress_proxy: None, listeners: [], upstreams: [], containers: [Container { name: "app", image: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", command: [], arguments: [], environment: {}, working_directory: "", user: None, mounts: [], mounts_pod_directory: false, root_size_bytes: Some(1073741824), file_limit: Some(FileLimit { soft: 1024, hard: 524288 }), added_capabilities: [], privileged: false, seccomp_unconfined: false, allow_privilege_escalation: false }], resources: Some(PodResources { memory_limit_bytes: Some(1073741824), swap_limit_bytes: Some(1073741824), process_limit: None }), restart: Never, auto_remove: false, stop_grace_period: Some(Duration { seconds: 10, nanos: 0 }), host_users: false, host_pid: false }
    socket files filled: [Some(SocketFile { uid: 0, gid: 0, mode: Some(384) }), Some(SocketFile { uid: 7, gid: 8, mode: Some(384) })]
    worker config filled: WorkerConfig { generation: 0, openings: [], denied_destinations: [], disable_forward_rule: false, published_ports: [], relay_limits: Some(RelayLimits { connections: Some(150000), tenant_connections: Some(128000), published_port_connections: Some(4096), pipes: Some(37500) }), output_bytes_per_second: Some(1048576), output_size_bytes: Some(10000000), store_reserve_bytes: Some(5000000000), pod_directory_size_bytes: Some(16777216), lookup_name_limit: Some(131072) }
    "#);
    Ok(())
}

/// Each field that a caller must set is left out in turn. A user with no uid is
/// refused, and is not taken for root, whose uid is 0.
#[test]
fn refuses_what_a_caller_leaves_out() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut whole = spec("aa", RestartPolicy::Never);
    whole.containers[0].user = Some(ContainerUser {
        uid: Some(0),
        gid: Some(0),
    });
    whole.containers[0].file_limit = Some(FileLimit { soft: 1, hard: 1 });
    whole.containers[0].mounts = vec![Mount {
        destination: "/tmp".to_owned(),
        read_only: false,
        source: Some(mount::Source::Scratch(Scratch { size_bytes: 1 })),
    }];
    whole.listeners = vec![Listener {
        name: "web".to_owned(),
        form: Some(listener::Form::Port(8080)),
        callers: vec![Caller {
            manager: Manager::Tenant.into(),
            who: Some(caller::Who::Pod("client".to_owned())),
        }],
    }];
    whole.upstreams = vec![Upstream {
        name: "store".to_owned(),
        to: Some(upstream::To::PodListener(PodListener {
            pod: "store".to_owned(),
            listener: "db".to_owned(),
        })),
        file: Some(SocketFile::default()),
    }];
    let without = |change: fn(&mut PodSpec)| {
        let mut spec = whole.clone();
        change(&mut spec);
        spec
    };
    for (label, spec) in [
        ("nothing", without(|_| {})),
        ("runtime", without(|spec| spec.runtime.clear())),
        ("restart", without(|spec| spec.restart = 0)),
        ("containers", without(|spec| spec.containers.clear())),
        (
            "a container's name",
            without(|spec| spec.containers[0].name.clear()),
        ),
        (
            "a container's image",
            without(|spec| spec.containers[0].image.clear()),
        ),
        (
            "a user's uid",
            without(|spec| {
                spec.containers[0].user = Some(ContainerUser {
                    uid: None,
                    gid: Some(0),
                });
            }),
        ),
        (
            "a user's gid",
            without(|spec| {
                spec.containers[0].user = Some(ContainerUser {
                    uid: Some(0),
                    gid: None,
                });
            }),
        ),
        (
            "a file limit's numbers",
            without(|spec| spec.containers[0].file_limit = Some(FileLimit::default())),
        ),
        (
            "a mount's destination",
            without(|spec| spec.containers[0].mounts[0].destination.clear()),
        ),
        (
            "a mount's source",
            without(|spec| spec.containers[0].mounts[0].source = None),
        ),
        (
            "a host path's path",
            without(|spec| {
                spec.containers[0].mounts[0].source =
                    Some(mount::Source::HostPath(HostPath::default()));
            }),
        ),
        (
            "scratch space's size",
            without(|spec| {
                spec.containers[0].mounts[0].source =
                    Some(mount::Source::Scratch(Scratch::default()));
            }),
        ),
        (
            "a listener's name",
            without(|spec| spec.listeners[0].name.clear()),
        ),
        (
            "a listener's form",
            without(|spec| spec.listeners[0].form = None),
        ),
        (
            "a caller's manager",
            without(|spec| spec.listeners[0].callers[0].manager = 0),
        ),
        (
            "a caller's pods",
            without(|spec| spec.listeners[0].callers[0].who = None),
        ),
        (
            "an upstream's name",
            without(|spec| spec.upstreams[0].name.clear()),
        ),
        (
            "an upstream's destination",
            without(|spec| spec.upstreams[0].to = None),
        ),
        (
            "an upstream's pod and listener",
            without(|spec| {
                spec.upstreams[0].to = Some(upstream::To::PodListener(PodListener::default()));
            }),
        ),
    ] {
        let mut state = ControlState::default();
        hand(
            &mut state,
            ControlChange::Configure(Configuration {
                namespaces: vec![namespace("shop")],
                ..Configuration::default()
            }),
        );
        let outcome = hand(
            &mut state,
            ControlChange::Start(Start {
                key: key("web"),
                manager: Manager::Operator,
                spec,
                pod_id: "id-1".to_owned(),
                spec_id: "id-1-spec".to_owned(),
                now: at(1),
            }),
        );
        writeln!(seen, "spec with {label} left out: {outcome}")?;
    }

    let mut shop = namespace("shop");
    shop.registry_keys = vec![RegistryKey {
        id: "ci".to_owned(),
        public_key: "a key".to_owned(),
    }];
    if let Some(config) = &mut shop.namespace_config {
        config.workload_user = Some(WorkloadUser {
            uid: Some(0),
            gid: Some(0),
            host_uid: 1000,
            host_gid: 1000,
        });
    }
    let configuration = Configuration {
        namespaces: vec![shop],
        removed_namespaces: Vec::new(),
        worker_config: Some(WorkerConfig {
            openings: vec![Opening {
                name: "dns".to_owned(),
                serves: Some(opening::Serves::Namespace("shop".to_owned())),
                destination: "10.1.2.3".to_owned(),
                port: 53,
            }],
            published_ports: vec![PublishedPort {
                address: "0.0.0.0".to_owned(),
                port: 80,
                namespace: "shop".to_owned(),
                to: Some(published_port::To::PodListener(PodListener {
                    pod: "web".to_owned(),
                    listener: "web".to_owned(),
                })),
            }],
            ..WorkerConfig::default()
        }),
    };
    let user = |change: fn(&mut WorkloadUser)| {
        let mut configuration = configuration.clone();
        if let Some(user) = configuration.namespaces[0]
            .namespace_config
            .as_mut()
            .and_then(|config| config.workload_user.as_mut())
        {
            change(user);
        }
        configuration
    };
    let worker = |change: fn(&mut WorkerConfig)| {
        let mut configuration = configuration.clone();
        if let Some(config) = &mut configuration.worker_config {
            change(config);
        }
        configuration
    };
    let key_without = |change: fn(&mut RegistryKey)| {
        let mut configuration = configuration.clone();
        change(&mut configuration.namespaces[0].registry_keys[0]);
        configuration
    };
    for (label, configuration) in [
        ("nothing", configuration.clone()),
        ("a registry key's id", key_without(|key| key.id.clear())),
        ("a registry key", key_without(|key| key.public_key.clear())),
        ("a workload user's uid", user(|user| user.uid = None)),
        ("a workload user's gid", user(|user| user.gid = None)),
        ("a workload user's host uid", user(|user| user.host_uid = 0)),
        ("a workload user's host gid", user(|user| user.host_gid = 0)),
        (
            "an opening's name",
            worker(|config| config.openings[0].name.clear()),
        ),
        (
            "an opening's pods",
            worker(|config| config.openings[0].serves = None),
        ),
        (
            "an opening's destination",
            worker(|config| config.openings[0].destination.clear()),
        ),
        (
            "an opening's port",
            worker(|config| config.openings[0].port = 0),
        ),
        (
            "a published port's address",
            worker(|config| config.published_ports[0].address.clear()),
        ),
        (
            "a published port's number",
            worker(|config| config.published_ports[0].port = 0),
        ),
        (
            "a published port's namespace",
            worker(|config| config.published_ports[0].namespace.clear()),
        ),
        (
            "a published port's destination",
            worker(|config| config.published_ports[0].to = None),
        ),
    ] {
        let outcome = hand(
            &mut ControlState::default(),
            ControlChange::Configure(configuration),
        );
        writeln!(seen, "config with {label} left out: {outcome}")?;
    }
    assert_snapshot!(seen, @r#"
    spec with nothing left out: stored 2 writes: [SendPod { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    spec with runtime left out: refused: the spec is refused: `runtime`: a spec must set it
    spec with restart left out: refused: the spec is refused: `restart`: a spec must set it
    spec with containers left out: refused: the spec is refused: `containers`: a pod has at least one container
    spec with a container's name left out: refused: the spec is refused: `containers[].name`: a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    spec with a container's image left out: refused: the spec is refused: `containers[app].image`: `` is not a digest, `sha256:` and 64 lowercase hexadecimal digits
    spec with a user's uid left out: refused: the spec is refused: `containers[app].user.uid`: a spec must set it, since an id of 0 is root
    spec with a user's gid left out: refused: the spec is refused: `containers[app].user.gid`: a spec must set it, since an id of 0 is root
    spec with a file limit's numbers left out: refused: the spec is refused: `containers[app].file_limit.soft`: it is 0, and at least 1 is taken
    spec with a mount's destination left out: refused: the spec is refused: `containers[app].mounts.destination`: `` is not an absolute path with no part that is empty, `.`, or `..`, and no NUL
    spec with a mount's source left out: refused: the spec is refused: `containers[app].mounts.source`: a mount must name its source
    spec with a host path's path left out: refused: the spec is refused: `containers[app].mounts.host_path.path`: ``: a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`
    spec with scratch space's size left out: refused: the spec is refused: `containers[app].mounts.scratch.size_bytes`: it is 0, and at least 1 is taken
    spec with a listener's name left out: refused: what the relay is told of the pod `shop.web` could not be made: `listeners.name`: ``: a name of this kind has 1 to 29 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    spec with a listener's form left out: refused: what the relay is told of the pod `shop.web` could not be made: `listeners.form`: the listener `web` names no form
    spec with a caller's manager left out: refused: what the relay is told of the pod `shop.web` could not be made: `manager`: it is not given
    spec with a caller's pods left out: refused: what the relay is told of the pod `shop.web` could not be made: `callers.who`: a caller list's entry names no pod
    spec with an upstream's name left out: refused: what the relay is told of the pod `shop.web` could not be made: `upstreams.name`: ``: a name of this kind has 1 to 29 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    spec with an upstream's destination left out: refused: what the relay is told of the pod `shop.web` could not be made: `upstreams.to`: the upstream `store` names no destination
    spec with an upstream's pod and listener left out: refused: what the relay is told of the pod `shop.web` could not be made: `pod_listener.pod`: ``: a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    config with nothing left out: stored 2 writes: [SendNamespaceConfig { namespace: "shop" }, SendWorkerConfig, ConfigChanged]
    config with a registry key's id left out: refused: what the registry is told of `shop` could not be made: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    config with a registry key left out: refused: what the registry is told of `shop` could not be made: a key's id is not empty and holds no control character, and its key is not empty and holds no NUL
    config with a workload user's uid left out: refused: `namespace_config.workload_user.uid` is not set
    config with a workload user's gid left out: refused: `namespace_config.workload_user.gid` is not set
    config with a workload user's host uid left out: refused: the workload user of `shop` is the host's root: name another host uid and gid
    config with a workload user's host gid left out: refused: the workload user of `shop` is the host's root: name another host uid and gid
    config with an opening's name left out: refused: `openings.name` is not set
    config with an opening's pods left out: refused: the opening `dns` names no destination
    config with an opening's destination left out: refused: the netwall's tables could not be made: `openings.destination`: ``: `` is not an IPv4 address or prefix
    config with an opening's port left out: refused: the netwall's tables could not be made: `openings.port`: 0 is no port
    config with a published port's address left out: refused: what the relay is told of the machine could not be made: `published_ports.address`: ``: invalid IPv4 address syntax
    config with a published port's number left out: refused: what the relay is told of the machine could not be made: `published_ports.port`: 0 is no port
    config with a published port's namespace left out: refused: the published port 0.0.0.0:80 names the namespace ``, and after this change no namespace has that name
    config with a published port's destination left out: refused: the published port 0.0.0.0:80 names no destination
    "#);
    Ok(())
}

/// The pod whose time is up first: one that is over, kept for its
/// namespace's time after its run ended. A pod that restarts by itself is
/// never over. One that does not is over too where it is stopped before a run
/// of its generation begins: from the end of the run before, which its
/// restart was stopping, or from its start where it never ran.
#[test]
fn finds_the_next_pod_whose_time_is_up() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut seen = String::new();
    let mut shop = namespace("shop");
    if let Some(config) = &mut shop.namespace_config {
        config.ended_run_retention = Some(Duration {
            seconds: 30,
            nanos: 0,
        });
    }
    for change in [
        ControlChange::Configure(Configuration {
            namespaces: vec![shop],
            ..Configuration::default()
        }),
        start("never", "id-1", spec("aa", RestartPolicy::Never)),
        start("always", "id-2", spec("aa", RestartPolicy::Always)),
        ControlChange::TakePodStatus(status("id-2", 1, "id-2-spec", PodRunState::Ended)),
    ] {
        hand(&mut state, change);
    }
    writeln!(seen, "none ended: {:?}", next_removal(&state))?;
    hand(
        &mut state,
        ControlChange::TakePodStatus(status("id-1", 1, "id-1-spec", PodRunState::Ended)),
    );
    writeln!(seen, "one ended: {:?}", next_removal(&state))?;
    writeln!(
        seen,
        "{}",
        hand(
            &mut state,
            ControlChange::Remove {
                key: key("never"),
                by: Removal::Retention
            }
        )
    )?;
    writeln!(seen, "after: {:?}", next_removal(&state))?;
    for change in [
        start("again", "id-3", spec("aa", RestartPolicy::Never)),
        ControlChange::Restart {
            key: key("again"),
            spec: None,
            spec_id: String::new(),
        },
        ControlChange::Stop { key: key("again") },
        ControlChange::TakePodStatus(stopped("id-3", 2, Some(PodRunState::Running))),
    ] {
        hand(&mut state, change);
    }
    writeln!(
        seen,
        "restarted, then stopped while its first run stops: {:?}",
        next_removal(&state)
    )?;
    hand(
        &mut state,
        ControlChange::TakePodStatus(stopped("id-3", 2, Some(PodRunState::Ended))),
    );
    writeln!(seen, "its first run ended: {:?}", next_removal(&state))?;
    for change in [
        start("quick", "id-4", spec("aa", RestartPolicy::Never)),
        ControlChange::Stop { key: key("quick") },
    ] {
        hand(&mut state, change);
    }
    writeln!(seen, "stopped before it ran: {:?}", next_removal(&state))?;
    hand(
        &mut state,
        ControlChange::TakePodStatus(stopped("id-4", 1, None)),
    );
    writeln!(seen, "its worker says so: {:?}", next_removal(&state))?;
    let quick = state.pod_by_id("id-4").ok_or("the pod is there")?;
    writeln!(
        seen,
        "its phase: {:?}",
        phase(quick, RestartPolicy::Never, state.status("id-4"))
    )?;
    assert_snapshot!(seen, @r#"
    none ended: None
    one ended: Some((PodKey { namespace: "shop", name: "never" }, Timestamp { seconds: 130, nanos: 0 }))
    stored 1 writes: [SendPodRemoved { pod_id: "id-1" }, PodChanged { pod_id: "id-1" }]
    after: None
    restarted, then stopped while its first run stops: None
    its first run ended: Some((PodKey { namespace: "shop", name: "again" }, Timestamp { seconds: 130, nanos: 0 }))
    stopped before it ran: Some((PodKey { namespace: "shop", name: "again" }, Timestamp { seconds: 130, nanos: 0 }))
    its worker says so: Some((PodKey { namespace: "shop", name: "quick" }, Timestamp { seconds: 31, nanos: 0 }))
    its phase: Ended
    "#);
    Ok(())
}

/// The state is the same whatever order its records' writes come in, since a
/// start applies every stored record in the store's order: a pod's key by its
/// id, and a namespace's pods, among them.
#[test]
fn applies_writes_in_any_order() -> Result<(), Box<dyn Error>> {
    let mut state = ControlState::default();
    let mut writes = Vec::new();
    for change in [
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop"), namespace("edge")],
            worker_config: Some(WorkerConfig::default()),
            ..Configuration::default()
        }),
        start("web", "id-1", spec("aa", RestartPolicy::Always)),
        start("job", "id-2", spec("aa", RestartPolicy::Never)),
        ControlChange::TakePodStatus(status("id-1", 1, "id-1-spec", PodRunState::Running)),
        ControlChange::Restart {
            key: key("web"),
            spec: Some(spec("bb", RestartPolicy::Always)),
            spec_id: "id-1-spec-2".to_owned(),
        },
        ControlChange::Stop { key: key("job") },
        ControlChange::Remove {
            key: key("job"),
            by: Removal::Caller,
        },
        ControlChange::TakeAbsence {
            pod_id: "id-2".to_owned(),
        },
        ControlChange::TakeWorkerStatus(WorkerStatus::default()),
    ] {
        let (_, made) = Control::decide(&state, change).map_err(|refusal| refusal.to_string())?;
        for write in &made {
            Control::apply(&mut state, write, 0);
        }
        writes.extend(made);
    }
    // The records the writes leave, one put a key, applied in reverse.
    let mut records: Vec<ControlRecord> = Vec::new();
    for write in writes {
        match write {
            Write::Put(record) => {
                records.retain(|kept| kept.key() != record.key());
                records.push(record);
            }
            Write::Remove(key) => records.retain(|kept| kept.key() != key),
        }
    }
    let mut reversed = ControlState::default();
    for record in records.into_iter().rev() {
        Control::apply(&mut reversed, &Write::Put(record), 0);
    }
    assert_eq!(described(&reversed), described(&state));
    assert_eq!(reversed.pod_by_id("id-1"), state.pod(&key("web")));
    assert_eq!(
        reversed
            .pods_of("shop")
            .map(|pod| pod.id.clone())
            .collect::<Vec<_>>(),
        ["id-1"]
    );
    assert_eq!(reversed.worker_status(), state.worker_status());
    Ok(())
}

/// The control role's records in a store, read back after the store is closed
/// and opened again.
#[tokio::test(flavor = "current_thread")]
async fn keeps_its_records_in_a_store() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let mut seen = String::new();
    let threads = TestThreads::default();
    let (database, _) =
        Database::<Control>::open(&threads, "control-db", Settings::new(directory.path())).await?;
    for change in [
        ControlChange::Configure(Configuration {
            namespaces: vec![namespace("shop"), namespace("edge")],
            worker_config: Some(WorkerConfig::default()),
            ..Configuration::default()
        }),
        ControlChange::Configure(Configuration {
            removed_namespaces: vec!["edge".to_owned()],
            ..Configuration::default()
        }),
        start("web", "id-1", spec("aa", RestartPolicy::Always)),
        ControlChange::TakePodStatus(status("id-1", 1, "id-1-spec", PodRunState::Running)),
        ControlChange::TakeWorkerStatus(Default::default()),
        ControlChange::TakeNamespaceStatus(NamespaceStatus {
            namespace: "shop".to_owned(),
            namespace_id: "shop-id".to_owned(),
            generation: 1,
            problems: vec!["a problem".to_owned()],
            id_block: Some(1),
        }),
    ] {
        match database.change(change).await {
            Outcome::Stored(_) => {}
            Outcome::Refused(refusal) => writeln!(seen, "refused: {refusal}")?,
            Outcome::NotStored(not_stored) => writeln!(seen, "not stored: {not_stored:?}")?,
        }
    }
    let before = described(database.snapshot().state());
    drop(database);
    threads.finish().await;
    let threads = TestThreads::default();
    let (database, opened) =
        Database::<Control>::open(&threads, "control-db", Settings::new(directory.path())).await?;
    writeln!(seen, "{opened:?}")?;
    let snapshot = database.snapshot();
    let state = snapshot.state();
    writeln!(
        seen,
        "the same after an open: {}",
        described(state) == before
    )?;
    writeln!(
        seen,
        "worker status {:?}, namespace statuses {:?}",
        state.worker_status().is_some(),
        state.namespace_statuses().keys().collect::<Vec<_>>()
    )?;
    seen.push_str(&before);
    drop(database);
    threads.finish().await;
    assert_snapshot!(seen, @r#"
    Opened { found: 3 }
    the same after an open: true
    worker status true, namespace statuses ["shop"]
    namespace shop shop-id generation 1
    worker config generation 1
    pod shop.web id-1 generation 1 Running spec id-1-spec status Some((1, Some(Running)))
    "#);
    Ok(())
}
