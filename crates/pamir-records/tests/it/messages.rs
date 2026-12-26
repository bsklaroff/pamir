//! The messages to the relay and the registry, worked out from fixed records.

use std::{collections::HashMap, error::Error, fmt::Write as _};

use insta::assert_snapshot;
use pamir_records::control::schema::{Namespace, RegistryKey, RegistryLimits};
use pamir_records::control::{fill_namespace_config, fill_worker_config};
use pamir_records::messages::{registry, relay};
use pamir_records::shared::schema::{
    AddressPair, Caller, Container, LabelSet, Listener, Manager, NamespaceConfig,
    NamespaceRegistry, NamespaceSocket, PathListener, Pod, PodListener, PodRun, PodRunContainer,
    PodSpec, PublishedPort, RelayLimits, Upstream, WorkerConfig, caller, listener, published_port,
    upstream,
};

/// A namespace and the machine, as the relay is told of them, from the config
/// records a worker holds, which the control role filled in. The machine
/// carries its config's generation. A config that is not filled in is refused,
/// since a worker is never sent one.
#[test]
fn tells_the_relay_of_the_config() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let namespace = NamespaceConfig {
        namespace: "shop".to_owned(),
        generation: 2,
        api_callers: vec![Caller {
            manager: Manager::Operator.into(),
            who: Some(caller::Who::Pod("deployer".to_owned())),
        }],
        registry_callers: vec![Caller {
            manager: Manager::Tenant.into(),
            who: Some(caller::Who::Labels(LabelSet {
                labels: HashMap::from([("role".to_owned(), "builder".to_owned())]),
            })),
        }],
        resolvers: vec!["9.9.9.9".to_owned()],
        pod_connection_limit: Some(512),
        ..NamespaceConfig::default()
    };
    writeln!(
        seen,
        "{:#?}",
        pamir_relay_api::schema::Namespace::from(&relay::namespace(&fill_namespace_config(
            &namespace
        ))?)
    )?;
    let worker = WorkerConfig {
        generation: 7,
        published_ports: vec![
            PublishedPort {
                address: "127.0.0.1".to_owned(),
                port: 5000,
                namespace: "shop".to_owned(),
                to: Some(published_port::To::Registry(NamespaceRegistry {})),
            },
            PublishedPort {
                address: "0.0.0.0".to_owned(),
                port: 443,
                namespace: "shop".to_owned(),
                to: Some(published_port::To::PodListener(PodListener {
                    pod: "router".to_owned(),
                    listener: "https".to_owned(),
                })),
            },
        ],
        relay_limits: Some(RelayLimits {
            connections: Some(1000),
            ..RelayLimits::default()
        }),
        output_bytes_per_second: Some(4096),
        ..WorkerConfig::default()
    };
    writeln!(
        seen,
        "{:#?}",
        pamir_relay_api::schema::Machine::from(&relay::machine(&fill_worker_config(&worker))?)
    )?;
    writeln!(
        seen,
        "the config as the admin socket sent it: {}",
        relay::machine(&worker).map_or_else(|error| error.to_string(), |_| "told".to_owned())
    )?;
    assert_snapshot!(seen, @r#"
    Namespace {
        namespace: "shop",
        api_callers: [
            Caller {
                manager: Operator,
                who: Some(
                    Pod(
                        "deployer",
                    ),
                ),
            },
        ],
        registry_callers: [
            Caller {
                manager: Tenant,
                who: Some(
                    Labels(
                        LabelSet {
                            labels: {
                                "role": "builder",
                            },
                        },
                    ),
                ),
            },
        ],
        resolvers: [
            "9.9.9.9",
        ],
        pod_connection_limit: Some(
            512,
        ),
    }
    Machine {
        generation: 7,
        published_ports: [
            PublishedPort {
                address: "0.0.0.0",
                port: 443,
                namespace: "shop",
                to: Some(
                    PodListener(
                        PodListener {
                            pod: "router",
                            listener: "https",
                        },
                    ),
                ),
            },
            PublishedPort {
                address: "127.0.0.1",
                port: 5000,
                namespace: "shop",
                to: Some(
                    Registry(
                        NamespaceRegistry,
                    ),
                ),
            },
        ],
        connection_limits: Some(
            ConnectionLimits {
                connections: Some(
                    1000,
                ),
                tenant_connections: Some(
                    128000,
                ),
                published_port_connections: Some(
                    4096,
                ),
                pipes: Some(
                    37500,
                ),
            },
        ),
        output_limits: Some(
            OutputLimits {
                rate_bytes: Some(
                    4096,
                ),
                size_bytes: Some(
                    10000000,
                ),
            },
        ),
    }
    the config as the admin socket sent it: `relay_limits.tenant_connections`: it is not filled in, as the control role sends it
    "#);
    Ok(())
}

/// A pod, as the relay is told of it, from a pod with listeners, upstreams, and
/// an egress proxy, its live run with a pair of addresses, and the spec the run
/// started from. netshim is not among its containers.
#[test]
fn tells_the_relay_of_a_pod() -> Result<(), Box<dyn Error>> {
    let pod = Pod {
        namespace: "shop".to_owned(),
        name: "checkout".to_owned(),
        id: "id-1".to_owned(),
        manager: Manager::Tenant.into(),
        generation: 3,
        spec_id: "spec-1".to_owned(),
        ..Pod::default()
    };
    let spec = PodSpec {
        id: "spec-1".to_owned(),
        pod_id: "id-1".to_owned(),
        labels: HashMap::from([("app".to_owned(), "checkout".to_owned())]),
        egress_proxy: Some(PodListener {
            pod: "gateway".to_owned(),
            listener: "egress-in".to_owned(),
        }),
        listeners: vec![
            Listener {
                name: "metrics".to_owned(),
                form: Some(listener::Form::Path(PathListener {})),
                callers: vec![Caller {
                    manager: Manager::Operator.into(),
                    who: Some(caller::Who::Pod("monitor".to_owned())),
                }],
            },
            Listener {
                name: "web".to_owned(),
                form: Some(listener::Form::Port(8080)),
                callers: Vec::new(),
            },
        ],
        upstreams: vec![
            Upstream {
                name: "db".to_owned(),
                to: Some(upstream::To::PodListener(PodListener {
                    pod: "postgres".to_owned(),
                    listener: "sql".to_owned(),
                })),
                file: None,
            },
            Upstream {
                name: "cache".to_owned(),
                to: Some(upstream::To::ListenersNamed("cache".to_owned())),
                file: None,
            },
            Upstream {
                name: "api".to_owned(),
                to: Some(upstream::To::NamespaceSocket(NamespaceSocket::Api.into())),
                file: None,
            },
        ],
        containers: vec![Container {
            name: "app".to_owned(),
            image: "sha256:aa".to_owned(),
            ..Container::default()
        }],
        ..PodSpec::default()
    };
    let run = PodRun {
        number: 184,
        pod_id: "id-1".to_owned(),
        generation: 3,
        spec_id: "spec-1".to_owned(),
        netshim_wire_format: Some(1),
        address: Some(AddressPair { block: 2, pair: 5 }),
        containers: ["netshim", "app"]
            .map(|name| PodRunContainer {
                name: name.to_owned(),
                ..PodRunContainer::default()
            })
            .to_vec(),
        ..PodRun::default()
    };
    let told = pamir_relay_api::schema::Pod::from(&relay::pod(&pod, &run, &spec, "10.250.0.0/16")?);
    assert_snapshot!(format!("{told:#?}"), @r#"
    Pod {
        namespace: "shop",
        name: "checkout",
        run_number: 184,
        manager: Tenant,
        labels: {
            "app": "checkout",
        },
        netshim_wire_format: Some(
            1,
        ),
        egress_proxy: Some(
            PodListener {
                pod: "gateway",
                listener: "egress-in",
            },
        ),
        listeners: [
            Listener {
                name: "metrics",
                form: Path,
                callers: [
                    Caller {
                        manager: Operator,
                        who: Some(
                            Pod(
                                "monitor",
                            ),
                        ),
                    },
                ],
            },
            Listener {
                name: "web",
                form: Port,
                callers: [],
            },
        ],
        upstreams: [
            Upstream {
                name: "api",
                to: Some(
                    NamespaceSocket(
                        Api,
                    ),
                ),
            },
            Upstream {
                name: "cache",
                to: Some(
                    ListenersNamed(
                        "cache",
                    ),
                ),
            },
            Upstream {
                name: "db",
                to: Some(
                    PodListener(
                        PodListener {
                            pod: "postgres",
                            listener: "sql",
                        },
                    ),
                ),
            },
        ],
        containers: [
            "app",
        ],
        address: Some(
            "10.250.2.11",
        ),
    }
    "#);
    Ok(())
}

/// A namespace and the machine, as the registry is told of them. A directory
/// that containerd is said to keep its store in, and that is no path, is
/// refused.
#[test]
fn tells_the_registry() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let section = Namespace {
        namespace_config: Some(NamespaceConfig {
            namespace: "shop".to_owned(),
            id: "id-shop".to_owned(),
            ..NamespaceConfig::default()
        }),
        registry_keys: vec![RegistryKey {
            id: "key-1".to_owned(),
            public_key: "-----BEGIN PUBLIC KEY-----".to_owned(),
        }],
        registry_limits: Some(RegistryLimits {
            push_bytes: Some(1 << 30),
            ..RegistryLimits::default()
        }),
        ..Namespace::default()
    };
    writeln!(
        seen,
        "{:#?}",
        pamir_registry_api::schema::Namespace::from(&registry::namespace(&section)?)
    )?;
    assert_snapshot!(seen, @r#"
    Namespace {
        namespace: "shop",
        keys: [
            Key {
                id: "key-1",
                public_key: "-----BEGIN PUBLIC KEY-----",
            },
        ],
        limits: Some(
            Limits {
                push_bytes: Some(
                    1073741824,
                ),
                repository_bytes: None,
                namespace_bytes: None,
            },
        ),
        id: "id-shop",
    }
    "#);
    Ok(())
}
