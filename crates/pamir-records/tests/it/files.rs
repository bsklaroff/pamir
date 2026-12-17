//! The relay's files, worked out from fixed records and written by
//! `pamir-state-files`.

use std::{collections::HashMap, error::Error, fmt::Write as _};

use insta::assert_snapshot;
use pamir_records::control::{fill_namespace_config, fill_worker_config};
use pamir_records::files::relay::{machine_file, namespace_file, pod_file};
use pamir_records::shared::schema::{
    AddressPair, Caller, Container, LabelSet, Listener, Manager, NamespaceConfig,
    NamespaceRegistry, NamespaceSocket, PathListener, Pod, PodListener, PodRun, PodRunContainer,
    PodSpec, PublishedPort, RelayLimits, Upstream, WorkerConfig, caller, listener, published_port,
    upstream,
};

/// A namespace's file and the machine's file, from the config records a
/// worker holds, which the control role filled in. A config that is not
/// filled in is refused, since a worker is never sent one.
#[test]
fn writes_the_config_files() -> Result<(), Box<dyn Error>> {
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
        "{}",
        String::from_utf8(namespace_file(&fill_namespace_config(&namespace))?.write()?)?
    )?;
    let worker = WorkerConfig {
        generation: 1,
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
        "{}",
        String::from_utf8(machine_file(&fill_worker_config(&worker))?.write()?)?
    )?;
    writeln!(
        seen,
        "the config as the admin socket sent it: {}",
        machine_file(&worker).map_or_else(|error| error.to_string(), |_| "written".to_owned())
    )?;
    assert_snapshot!(seen, @r#"
    {
      "version": 1,
      "namespace": "shop",
      "api_callers": [
        {
          "manager": "operator",
          "name": "deployer"
        }
      ],
      "registry_callers": [
        {
          "manager": "tenant",
          "labels": [
            [
              "role",
              "builder"
            ]
          ]
        }
      ],
      "resolvers": [
        "9.9.9.9"
      ],
      "pod_connection_limit": 512
    }

    {
      "version": 1,
      "host_ports": [
        {
          "address": "0.0.0.0",
          "port": 443,
          "namespace": "shop",
          "to": {
            "pod": "router",
            "listener": "https"
          }
        },
        {
          "address": "127.0.0.1",
          "port": 5000,
          "namespace": "shop",
          "to": {
            "namespace": "registry"
          }
        }
      ],
      "connection_limits": {
        "connections": 1000,
        "tenant_connections": 128000,
        "published_port_connections": 4096,
        "pipes": 37500
      },
      "output_limits": {
        "rate_bytes": 4096,
        "size_bytes": 10000000
      }
    }

    the config as the admin socket sent it: `relay_limits.tenant_connections`: it is not filled in, as the control role sends it
    "#);
    Ok(())
}

/// A pod's file, from a pod with listeners, upstreams, and an egress proxy,
/// its live run with a pair of addresses, and the spec the run started from.
#[test]
fn writes_a_pods_file() -> Result<(), Box<dyn Error>> {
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
    let written = String::from_utf8(pod_file(&pod, &run, &spec, "10.250.0.0/16")?.write()?)?;
    assert_snapshot!(written, @r#"
    {
      "version": 1,
      "run_number": "184",
      "namespace": "shop",
      "pod": "checkout",
      "manager": "tenant",
      "labels": [
        [
          "app",
          "checkout"
        ]
      ],
      "netshim_wire_format": 1,
      "egress_proxy": {
        "pod": "gateway",
        "listener": "egress-in"
      },
      "listeners": [
        {
          "name": "metrics",
          "form": "path",
          "callers": [
            {
              "manager": "operator",
              "name": "monitor"
            }
          ]
        },
        {
          "name": "web",
          "form": "port",
          "callers": []
        }
      ],
      "upstreams": [
        {
          "name": "api",
          "to": {
            "namespace": "api"
          }
        },
        {
          "name": "cache",
          "to": {
            "listeners": "cache"
          }
        },
        {
          "name": "db",
          "to": {
            "pod": "postgres",
            "listener": "sql"
          }
        }
      ],
      "containers": [
        "app"
      ],
      "address": "10.250.2.11"
    }
    "#);
    Ok(())
}
