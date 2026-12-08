use std::{
    error::Error,
    fmt::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str,
};

use insta::assert_snapshot;
use pamir_identifiers as name;
use pamir_state_files::{
    Caller, Manager,
    relay::{
        ConnectionLimits, Machine, Namespace, NamespaceParts, OutputLimits, PodListener,
        PortTarget, PublishedPort,
    },
};
use serde_json::json;

use crate::{changed, cut_at_every_length, each_field_added_and_removed, labels};

/// The exact bytes of a namespace's file for the relay, read back. `system`
/// has no management API, so its file names no caller of one.
#[test]
fn a_namespaces_file_as_bytes() -> Result<(), Box<dyn Error>> {
    let yaac = Namespace::new(NamespaceParts {
        namespace: "yaac".parse()?,
        api_callers: vec![Caller::pod(Manager::Operator, "server".parse()?)],
        registry_callers: vec![
            Caller::labels(Manager::Tenant, labels(&[("role", "builder")])?)?,
            Caller::pod(Manager::Operator, "proxy".parse()?),
        ],
        resolvers: vec![
            IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)),
            IpAddr::V6(Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0, 0xfe)),
        ],
        pod_connection_limit: 1024,
    })?;
    let bytes = yaac.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "namespace": "yaac",
      "api_callers": [
        {
          "manager": "operator",
          "name": "server"
        }
      ],
      "registry_callers": [
        {
          "manager": "operator",
          "name": "proxy"
        },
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
        "9.9.9.9",
        "2620:fe::fe"
      ],
      "pod_connection_limit": 1024
    }
    "#);
    assert_eq!(Namespace::read(&bytes, &"yaac".parse()?)?, yaac);

    let empty = Namespace::new(NamespaceParts {
        namespace: "test-1".parse()?,
        api_callers: Vec::new(),
        registry_callers: Vec::new(),
        resolvers: Vec::new(),
        pod_connection_limit: 1024,
    })?;
    let bytes = empty.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "namespace": "test-1",
      "api_callers": [],
      "registry_callers": [],
      "resolvers": [],
      "pod_connection_limit": 1024
    }
    "#);
    assert_eq!(Namespace::read(&bytes, &"test-1".parse()?)?, empty);

    let mut outcomes = String::new();
    writeln!(
        outcomes,
        "system with a caller of its management API: {:?}",
        Namespace::new(NamespaceParts {
            namespace: "system".parse()?,
            api_callers: vec![Caller::pod(Manager::Operator, "memory".parse()?)],
            registry_callers: Vec::new(),
            resolvers: Vec::new(),
            pod_connection_limit: 1024,
        })
    )?;
    writeln!(
        outcomes,
        "a resolver twice: {:?}",
        Namespace::new(NamespaceParts {
            namespace: "yaac".parse()?,
            api_callers: Vec::new(),
            registry_callers: Vec::new(),
            resolvers: vec![IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)); 2],
            pod_connection_limit: 1024,
        })
    )?;
    assert_snapshot!(outcomes, @r#"
    system with a caller of its management API: Err(SystemApi)
    a resolver twice: Err(Repeated { set: "resolvers", entry: "9.9.9.9" })
    "#);
    Ok(())
}

/// The reader refuses a namespace's file that says anything pamird could not
/// have written, and one cut short at any byte.
#[test]
fn namespaces_files_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let bytes = Namespace::new(NamespaceParts {
        namespace: "yaac".parse()?,
        api_callers: vec![Caller::pod(Manager::Operator, "server".parse()?)],
        registry_callers: vec![Caller::labels(
            Manager::Tenant,
            labels(&[("role", "builder")])?,
        )?],
        resolvers: vec![IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))],
        pod_connection_limit: 1024,
    })?
    .write()?;
    let namespace: name::Namespace = "yaac".parse()?;
    let read = |bytes: &[u8]| Namespace::read(bytes, &namespace);
    assert_snapshot!(each_field_added_and_removed(&bytes, read)?, @"
    /surprise added: refused
    /api_callers removed: refused
    /namespace removed: refused
    /pod_connection_limit removed: refused
    /registry_callers removed: refused
    /resolvers removed: refused
    /version removed: malformed
    /api_callers/0/surprise added: refused
    /api_callers/0/manager removed: refused
    /api_callers/0/name removed: refused
    /registry_callers/0/surprise added: refused
    /registry_callers/0/labels removed: refused
    /registry_callers/0/manager removed: refused
    ");

    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "another namespace's file",
            changed(&bytes, "/namespace", json!("test-1"))?,
        ),
        (
            "callers out of order",
            changed(
                &bytes,
                "/api_callers",
                json!([
                    {"manager": "tenant", "name": "a"},
                    {"manager": "operator", "name": "b"},
                ]),
            )?,
        ),
        (
            "a resolver spelled otherwise",
            changed(&bytes, "/resolvers/0", json!("2620:FE::FE"))?,
        ),
        (
            "a limit past 32 bits",
            changed(&bytes, "/pod_connection_limit", json!(4_294_967_296_u64))?,
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    another namespace's file: Err(Refused { run_number: None, reason: "the file is for namespace test-1, and its name is for namespace yaac" })
    callers out of order: Err(Refused { run_number: None, reason: "a field is not written as this version writes it" })
    a resolver spelled otherwise: Err(Refused { run_number: None, reason: "a field is not written as this version writes it" })
    a limit past 32 bits: Err(Refused { run_number: None, reason: "invalid value: integer `4294967296`, expected u32 at line 9 column 36" })
    "#);

    cut_at_every_length(&bytes, read)?;
    Ok(())
}

/// The machine's file for the relay: its published ports, a port to a pod's
/// listener and a port to a namespace's registry, sorted by address and port.
#[test]
fn the_machines_file_as_bytes() -> Result<(), Box<dyn Error>> {
    let machine = Machine::new(
        vec![
            PublishedPort {
                address: Ipv4Addr::LOCALHOST,
                port: 8790.try_into()?,
                namespace: "yaac".parse()?,
                to: PortTarget::Listener(PodListener {
                    pod: "server".parse()?,
                    listener: "api".parse()?,
                }),
            },
            PublishedPort {
                address: Ipv4Addr::LOCALHOST,
                port: 5000.try_into()?,
                namespace: "system".parse()?,
                to: PortTarget::Registry,
            },
        ],
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?;
    let bytes = machine.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "host_ports": [
        {
          "address": "127.0.0.1",
          "port": 5000,
          "namespace": "system",
          "to": {
            "namespace": "registry"
          }
        },
        {
          "address": "127.0.0.1",
          "port": 8790,
          "namespace": "yaac",
          "to": {
            "pod": "server",
            "listener": "api"
          }
        }
      ],
      "connection_limits": {
        "connections": 150000,
        "tenant_connections": 128000,
        "published_port_connections": 4096,
        "pipes": 37500
      },
      "output_limits": {
        "rate_bytes": 1048576,
        "size_bytes": 10000000
      }
    }
    "#);
    assert_eq!(Machine::read(&bytes)?, machine);

    let unpublished = Machine::new(Vec::new(), ConnectionLimits::DEFAULT, OutputLimits::DEFAULT)?;
    let bytes = unpublished.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "host_ports": [],
      "connection_limits": {
        "connections": 150000,
        "tenant_connections": 128000,
        "published_port_connections": 4096,
        "pipes": 37500
      },
      "output_limits": {
        "rate_bytes": 1048576,
        "size_bytes": 10000000
      }
    }
    "#);
    assert_eq!(Machine::read(&bytes)?, unpublished);

    let port = PublishedPort {
        address: Ipv4Addr::UNSPECIFIED,
        port: 8443.try_into()?,
        namespace: "yaac".parse()?,
        to: PortTarget::Registry,
    };
    assert_snapshot!(
        format!(
            "{:?}",
            Machine::new(vec![port.clone(), port], ConnectionLimits::DEFAULT, OutputLimits::DEFAULT)
        ),
        @r#"Err(Repeated { set: "host_ports", entry: "0.0.0.0:8443" })"#
    );
    Ok(())
}

/// The reader refuses a machine's file that says anything pamird could not
/// have written, and one cut short at any byte.
#[test]
fn machines_files_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let bytes = Machine::new(
        vec![
            PublishedPort {
                address: Ipv4Addr::LOCALHOST,
                port: 5000.try_into()?,
                namespace: "system".parse()?,
                to: PortTarget::Registry,
            },
            PublishedPort {
                address: Ipv4Addr::LOCALHOST,
                port: 8790.try_into()?,
                namespace: "yaac".parse()?,
                to: PortTarget::Listener(PodListener {
                    pod: "server".parse()?,
                    listener: "api".parse()?,
                }),
            },
        ],
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?
    .write()?;
    assert_snapshot!(each_field_added_and_removed(&bytes, Machine::read)?, @"
    /surprise added: refused
    /connection_limits removed: refused
    /host_ports removed: refused
    /output_limits removed: refused
    /version removed: malformed
    /connection_limits/surprise added: refused
    /connection_limits/connections removed: refused
    /connection_limits/pipes removed: refused
    /connection_limits/published_port_connections removed: refused
    /connection_limits/tenant_connections removed: refused
    /host_ports/0/surprise added: refused
    /host_ports/0/address removed: refused
    /host_ports/0/namespace removed: refused
    /host_ports/0/port removed: refused
    /host_ports/0/to removed: refused
    /host_ports/0/to/surprise added: refused
    /host_ports/0/to/namespace removed: refused
    /host_ports/1/surprise added: refused
    /host_ports/1/address removed: refused
    /host_ports/1/namespace removed: refused
    /host_ports/1/port removed: refused
    /host_ports/1/to removed: refused
    /host_ports/1/to/surprise added: refused
    /host_ports/1/to/listener removed: refused
    /host_ports/1/to/pod removed: refused
    /output_limits/surprise added: refused
    /output_limits/rate_bytes removed: refused
    /output_limits/size_bytes removed: refused
    ");

    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "ports out of order",
            changed(&bytes, "/host_ports/0/port", json!(9000))?,
        ),
        (
            "a port to a management API",
            changed(&bytes, "/host_ports/0/to", json!({"namespace": "api"}))?,
        ),
        (
            "a port's target given as text",
            changed(&bytes, "/host_ports/0/to", json!("registry"))?,
        ),
        ("port 0", changed(&bytes, "/host_ports/0/port", json!(0))?),
        (
            "an IPv6 port",
            changed(&bytes, "/host_ports/0/address", json!("::1"))?,
        ),
        (
            "a port's pod given twice",
            String::from_utf8(bytes.clone())?
                .replace(r#""pod": "server""#, r#""pod": "router", "pod": "server""#)
                .into_bytes(),
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", Machine::read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    ports out of order: Err(Refused { run_number: None, reason: "a field is not written as this version writes it" })
    a port to a management API: Err(Refused { run_number: None, reason: "a published port never leads to a namespace's management API" })
    a port's target given as text: Err(Refused { run_number: None, reason: "invalid type: string \"registry\", expected a published port's target, an object of `pod` and `listener`, or `namespace` at line 13 column 22" })
    port 0: Err(Refused { run_number: None, reason: "invalid value: integer `0`, expected a nonzero u16 at line 12 column 15" })
    an IPv6 port: Err(Refused { run_number: None, reason: "invalid IPv4 address syntax at line 10 column 22" })
    a port's pod given twice: Err(Refused { run_number: None, reason: "duplicate field `pod` at line 17 column 30" })
    "#);

    cut_at_every_length(&bytes, Machine::read)?;
    Ok(())
}
