//! The messages to the relay: a pod, a namespace, and the machine.

use std::{collections::HashMap, error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_identifiers::{NamespaceSocket, Run, RunNumber};
use pamir_relay_api::{
    Caller, ConnectionLimits, Label, Labels, Listener, ListenerForm, Machine, Manager, Namespace,
    NamespaceParts, Netshim, OutputLimits, Pod, PodListener, PodParts, PortTarget, PublishedPort,
    ShapeError, Target, Upstream, schema,
};

fn labels(pairs: &[(&str, &str)]) -> Result<Labels, ShapeError> {
    Labels::new(
        pairs
            .iter()
            .map(|(key, value)| Label {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            })
            .collect(),
    )
}

/// A pod with every field set, its lists out of order.
fn checkout() -> Result<PodParts, Box<dyn Error>> {
    Ok(PodParts {
        run: Run {
            namespace: "shop".parse()?,
            pod: "checkout-3".parse()?,
            number: RunNumber::new(184),
        },
        manager: Manager::Tenant,
        labels: labels(&[("tier", "backend"), ("app", "checkout")])?,
        netshim: Some(Netshim { wire_format: 1 }),
        egress_proxy: Some(PodListener {
            pod: "gateway".parse()?,
            listener: "egress-in".parse()?,
        }),
        listeners: vec![
            Listener::new(
                "web".parse()?,
                ListenerForm::Port,
                vec![
                    Caller::labels(Manager::Operator, labels(&[("role", "router")])?)?,
                    Caller::pod(Manager::Operator, "monitor".parse()?),
                ],
            )?,
            Listener::new("metrics".parse()?, ListenerForm::Path, Vec::new())?,
        ],
        upstreams: vec![
            Upstream {
                name: "db".parse()?,
                to: Target::Listener(PodListener {
                    pod: "postgres".parse()?,
                    listener: "sql".parse()?,
                }),
            },
            Upstream {
                name: "cache".parse()?,
                to: Target::Listeners("cache".parse()?),
            },
            Upstream {
                name: "api".parse()?,
                to: Target::Namespace(NamespaceSocket::Api),
            },
        ],
        containers: vec!["migrate".parse()?, "app".parse()?],
        address: Some("10.250.2.11".parse()?),
    })
}

fn shop() -> Result<NamespaceParts, Box<dyn Error>> {
    Ok(NamespaceParts {
        namespace: "shop".parse()?,
        api_callers: vec![Caller::pod(Manager::Operator, "deployer".parse()?)],
        registry_callers: vec![Caller::labels(
            Manager::Tenant,
            labels(&[("role", "builder")])?,
        )?],
        resolvers: vec!["9.9.9.9".parse()?, "2620:fe::fe".parse()?],
        pod_connection_limit: 1024,
    })
}

fn ports() -> Result<Vec<PublishedPort>, Box<dyn Error>> {
    Ok(vec![
        PublishedPort {
            address: "127.0.0.1".parse()?,
            port: "8080".parse()?,
            namespace: "shop".parse()?,
            to: PortTarget::Listener(PodListener {
                pod: "storefront".parse()?,
                listener: "web".parse()?,
            }),
        },
        PublishedPort {
            address: "127.0.0.1".parse()?,
            port: "5000".parse()?,
            namespace: "shop".parse()?,
            to: PortTarget::Registry,
        },
    ])
}

/// Each value becomes its message, its sets in order, and reads back as the
/// same value. A message whose sets are in another order gives an equal value,
/// so the relay sees no change where there is none.
#[test]
fn each_value_reads_back() -> Result<(), Box<dyn Error>> {
    let mut messages = String::new();
    // One label, since a message's map prints in no order.
    let pod = Pod::new(PodParts {
        labels: labels(&[("app", "checkout")])?,
        ..checkout()?
    })?;
    let message = schema::Pod::from(&pod);
    writeln!(messages, "{message:#?}")?;
    let mut reversed = message.clone();
    reversed.listeners.reverse();
    reversed.upstreams.reverse();
    reversed.containers.reverse();
    assert_eq!(Pod::try_from(message)?, pod);
    assert_eq!(Pod::try_from(reversed)?, pod);
    let labeled = Pod::new(checkout()?)?;
    assert_eq!(Pod::try_from(schema::Pod::from(&labeled))?, labeled);
    let bare = Pod::new(PodParts {
        netshim: None,
        egress_proxy: None,
        listeners: Vec::new(),
        upstreams: Vec::new(),
        address: None,
        ..checkout()?
    })?;
    assert_eq!(Pod::try_from(schema::Pod::from(&bare))?, bare);

    let namespace = Namespace::new(shop()?)?;
    let message = schema::Namespace::from(&namespace);
    writeln!(messages, "{message:#?}")?;
    assert_eq!(Namespace::try_from(message)?, namespace);

    let machine = Machine::new(
        7,
        ports()?,
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?;
    let message = schema::Machine::from(&machine);
    writeln!(messages, "{message:#?}")?;
    assert_eq!(Machine::try_from(message)?, machine);
    assert_snapshot!(messages, @r#"
    Pod {
        namespace: "shop",
        name: "checkout-3",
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
                callers: [],
            },
            Listener {
                name: "web",
                form: Port,
                callers: [
                    Caller {
                        manager: Operator,
                        who: Some(
                            Pod(
                                "monitor",
                            ),
                        ),
                    },
                    Caller {
                        manager: Operator,
                        who: Some(
                            Labels(
                                LabelSet {
                                    labels: {
                                        "role": "router",
                                    },
                                },
                            ),
                        ),
                    },
                ],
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
            "migrate",
        ],
        address: Some(
            "10.250.2.11",
        ),
    }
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
            "2620:fe::fe",
        ],
        pod_connection_limit: Some(
            1024,
        ),
    }
    Machine {
        generation: 7,
        published_ports: [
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
            PublishedPort {
                address: "127.0.0.1",
                port: 8080,
                namespace: "shop",
                to: Some(
                    PodListener(
                        PodListener {
                            pod: "storefront",
                            listener: "web",
                        },
                    ),
                ),
            },
        ],
        connection_limits: Some(
            ConnectionLimits {
                connections: Some(
                    150000,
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
                    1048576,
                ),
                size_bytes: Some(
                    10000000,
                ),
            },
        ),
    }
    "#);
    Ok(())
}

/// Every message the relay refuses, with the sentence it answers the run with
/// or logs: a name that is no name, a field left out, a value that is not
/// given, two entries of a set that are one, and what no pod, namespace, or
/// machine may be.
#[test]
fn refuses_what_does_not_check() -> Result<(), Box<dyn Error>> {
    let mut refused = String::new();
    let pod = schema::Pod::from(&Pod::new(checkout()?)?);
    let listener = schema::PodListener {
        pod: "checkout-3".to_owned(),
        listener: "web".to_owned(),
    };
    type Change<T> = Box<dyn Fn(&mut T)>;
    let itself = listener.clone();
    let changes: Vec<(&str, Change<schema::Pod>)> = vec![
        (
            "a namespace that leads elsewhere",
            Box::new(|pod| pod.namespace = "../shop".to_owned()),
        ),
        ("no name", Box::new(|pod| pod.name = String::new())),
        ("no run", Box::new(|pod| pod.run_number = 0)),
        ("no manager", Box::new(|pod| pod.manager = 0)),
        ("a manager of no kind", Box::new(|pod| pod.manager = 9)),
        (
            "a wire format past a byte",
            Box::new(|pod| pod.netshim_wire_format = Some(256)),
        ),
        (
            "a container that is no name",
            Box::new(|pod| pod.containers[0] = "App".to_owned()),
        ),
        (
            "a container named netshim",
            Box::new(|pod| pod.containers[0] = "netshim".to_owned()),
        ),
        (
            "a container twice",
            Box::new(|pod| pod.containers[0] = pod.containers[1].clone()),
        ),
        (
            "a listener of a reserved name",
            Box::new(|pod| pod.listeners[0].name = "ingress".to_owned()),
        ),
        (
            "a listener with no form",
            Box::new(|pod| pod.listeners[0].form = 0),
        ),
        (
            "a caller twice",
            Box::new(|pod| pod.listeners[1].callers[0] = pod.listeners[1].callers[1].clone()),
        ),
        (
            "a caller of no pod",
            Box::new(|pod| pod.listeners[1].callers[0].who = None),
        ),
        (
            "a caller by no label",
            Box::new(|pod| {
                pod.listeners[1].callers[0].who =
                    Some(schema::caller::Who::Labels(schema::LabelSet {
                        labels: HashMap::new(),
                    }));
            }),
        ),
        (
            "an upstream with a listener's name",
            Box::new(|pod| pod.upstreams[0].name = "web".to_owned()),
        ),
        (
            "an upstream to nowhere",
            Box::new(|pod| pod.upstreams[0].to = None),
        ),
        (
            "an upstream to no socket",
            Box::new(|pod| {
                pod.upstreams[0].to = Some(schema::upstream::To::NamespaceSocket(0));
            }),
        ),
        (
            "an upstream to the pod itself",
            Box::new(move |pod| {
                pod.upstreams[0].to = Some(schema::upstream::To::PodListener(itself.clone()));
            }),
        ),
        (
            "an egress proxy in the pod itself",
            Box::new(move |pod| pod.egress_proxy = Some(listener.clone())),
        ),
        (
            "listeners and no netshim",
            Box::new(|pod| pod.netshim_wire_format = None),
        ),
        (
            "an address that is none",
            Box::new(|pod| pod.address = Some("10.250.2".to_owned())),
        ),
    ];
    for (case, change) in changes {
        let mut changed = pod.clone();
        change(&mut changed);
        writeln!(refused, "{case}: {}", outcome(Pod::try_from(changed)))?;
    }

    let namespace = schema::Namespace::from(&Namespace::new(shop()?)?);
    let changes: Vec<(&str, Change<schema::Namespace>)> = vec![
        (
            "system with a caller of its management API",
            Box::new(|namespace| namespace.namespace = "system".to_owned()),
        ),
        (
            "a resolver twice",
            Box::new(|namespace| namespace.resolvers[1] = "9.9.9.9".to_owned()),
        ),
        (
            "a resolver by name",
            Box::new(|namespace| namespace.resolvers[1] = "dns.example".to_owned()),
        ),
        (
            "no limit",
            Box::new(|namespace| namespace.pod_connection_limit = None),
        ),
    ];
    for (case, change) in changes {
        let mut changed = namespace.clone();
        change(&mut changed);
        writeln!(refused, "{case}: {}", outcome(Namespace::try_from(changed)))?;
    }

    let machine = schema::Machine::from(&Machine::new(
        7,
        ports()?,
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?);
    let changes: Vec<(&str, Change<schema::Machine>)> = vec![
        (
            "a port twice",
            Box::new(|machine| machine.published_ports[0].port = 8080),
        ),
        (
            "port 0",
            Box::new(|machine| machine.published_ports[0].port = 0),
        ),
        (
            "a port to nowhere",
            Box::new(|machine| machine.published_ports[0].to = None),
        ),
        (
            "an IPv6 address",
            Box::new(|machine| machine.published_ports[0].address = "::1".to_owned()),
        ),
        (
            "no limits on connections",
            Box::new(|machine| machine.connection_limits = None),
        ),
        (
            "one limit left out",
            Box::new(|machine| {
                machine.output_limits = Some(schema::OutputLimits {
                    rate_bytes: Some(1),
                    size_bytes: None,
                });
            }),
        ),
    ];
    for (case, change) in changes {
        let mut changed = machine.clone();
        change(&mut changed);
        writeln!(refused, "{case}: {}", outcome(Machine::try_from(changed)))?;
    }
    assert_snapshot!(refused, @r#"
    a namespace that leads elsewhere: `namespace` "../shop": a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    no name: `name` "": a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    no run: `run_number` is not given
    no manager: `manager` is not given
    a manager of no kind: `manager` is not given
    a wire format past a byte: `netshim_wire_format` "256": number too large to fit in target type
    a container that is no name: `containers` "App": a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit
    a container named netshim: `containers` "netshim": the name is reserved for Pamir's own use
    a container twice: `containers` holds `migrate` twice
    a listener of a reserved name: `listeners.name` "ingress": the name is reserved for Pamir's own use
    a listener with no form: `listeners.form` is not given
    a caller twice: `callers` holds `operator pods carrying role=router` twice
    a caller of no pod: `callers.who` is not given
    a caller by no label: a caller by label names no label
    an upstream with a listener's name: `listeners and upstreams` holds `web` twice
    an upstream to nowhere: `upstreams.to` is not given
    an upstream to no socket: `upstreams.namespace_socket` is not given
    an upstream to the pod itself: a pod's egress proxy or upstream leads to the pod itself
    an egress proxy in the pod itself: a pod's egress proxy or upstream leads to the pod itself
    listeners and no netshim: a pod with no netshim has an egress proxy, a listener, or an upstream
    an address that is none: `address` "10.250.2": invalid IPv4 address syntax
    system with a caller of its management API: `system` has no management API, so no caller of one
    a resolver twice: `resolvers` holds `9.9.9.9` twice
    a resolver by name: `resolvers` "dns.example": invalid IP address syntax
    no limit: `pod_connection_limit` is not given
    a port twice: `published_ports` holds `127.0.0.1:8080` twice
    port 0: `published_ports.port` "0": a port is from 1 to 65535
    a port to nowhere: `published_ports.to` is not given
    an IPv6 address: `published_ports.address` "::1": invalid IPv4 address syntax
    no limits on connections: `connection_limits` is not given
    one limit left out: `output_limits.size_bytes` is not given
    "#);
    Ok(())
}

fn outcome<T>(read: Result<T, ShapeError>) -> String {
    read.map_or_else(|error| error.to_string(), |_| "taken".to_owned())
}

/// A caller list's entry by label admits a pod that carries every label it
/// names, each with its value.
#[test]
fn labels_carry_those_of_an_entry() -> Result<(), Box<dyn Error>> {
    let pod = labels(&[("app", "checkout"), ("tier", "backend")])?;
    let mut carried = String::new();
    for entry in [
        &[("app", "checkout")][..],
        &[("tier", "backend"), ("app", "checkout")],
        &[("app", "router")],
        &[("app", "checkout"), ("role", "builder")],
    ] {
        writeln!(carried, "{entry:?}: {}", pod.carries(&labels(entry)?))?;
    }
    writeln!(
        carried,
        "one key twice: {}",
        outcome(labels(&[("app", "a"), ("app", "b")]))
    )?;
    assert_snapshot!(carried, @r#"
    [("app", "checkout")]: true
    [("tier", "backend"), ("app", "checkout")]: true
    [("app", "router")]: false
    [("app", "checkout"), ("role", "builder")]: false
    one key twice: `labels` holds `app` twice
    "#);
    Ok(())
}
