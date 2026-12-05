use std::{error::Error, fmt::Write, net::Ipv4Addr, str};

use insta::assert_snapshot;
use pamir_state_files::{
    Caller, Manager, Run, RunNumber,
    relay::{
        Listener, ListenerForm, NamespaceSocket, Netshim, Pod, PodListener, PodParts, Target,
        Upstream,
    },
};
use pamir_wire_format::name::{Namespace, PodName};
use serde_json::json;

use crate::{changed, cut_at_every_length, each_field_added_and_removed, labels};

/// A workspace with an egress proxy, a listener of each form with a caller of
/// each of the four shapes, and an upstream of each kind of target.
fn workspace() -> Result<Pod, Box<dyn Error>> {
    Ok(Pod::new(PodParts {
        run: Run {
            namespace: "yaac".parse()?,
            pod: "ws-3".parse()?,
            number: RunNumber::new(184),
        },
        manager: Manager::Tenant,
        labels: labels(&[("role", "workspace"), ("project", "atlas")])?,
        netshim: Some(Netshim { wire_format: 1 }),
        egress_proxy: Some(PodListener {
            pod: "proxy".parse()?,
            listener: "egress-in".parse()?,
        }),
        listeners: vec![
            Listener::new(
                "web".parse()?,
                ListenerForm::Port,
                vec![
                    Caller::labels(Manager::Tenant, labels(&[("role", "reviewer")])?)?,
                    Caller::pod(Manager::Tenant, "ws-4".parse()?),
                    Caller::labels(Manager::Operator, labels(&[("role", "router")])?)?,
                ],
            )?,
            Listener::new(
                "stream".parse()?,
                ListenerForm::Path,
                vec![Caller::pod(Manager::Operator, "server".parse()?)],
            )?,
        ],
        upstreams: vec![
            Upstream {
                name: "site".parse()?,
                to: Target::Listeners("site".parse()?),
            },
            Upstream {
                name: "public".parse()?,
                to: Target::Listener(PodListener {
                    pod: "router".parse()?,
                    listener: "public".parse()?,
                }),
            },
            Upstream {
                name: "api".parse()?,
                to: Target::Namespace(NamespaceSocket::Api),
            },
            Upstream {
                name: "images".parse()?,
                to: Target::Namespace(NamespaceSocket::Registry),
            },
        ],
        containers: vec!["workspace".parse()?, "tree".parse()?],
        address: None,
    })?)
}

/// The exact bytes of a pod's file, and each read back. A writer sorts every
/// set, so a pod made with its lists in any order is written one way.
#[test]
fn a_pods_file_as_bytes() -> Result<(), Box<dyn Error>> {
    let workspace = workspace()?;
    let bytes = workspace.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "run_number": "184",
      "namespace": "yaac",
      "pod": "ws-3",
      "manager": "tenant",
      "labels": [
        [
          "project",
          "atlas"
        ],
        [
          "role",
          "workspace"
        ]
      ],
      "netshim_wire_format": 1,
      "egress_proxy": {
        "pod": "proxy",
        "listener": "egress-in"
      },
      "listeners": [
        {
          "name": "stream",
          "form": "path",
          "callers": [
            {
              "manager": "operator",
              "name": "server"
            }
          ]
        },
        {
          "name": "web",
          "form": "port",
          "callers": [
            {
              "manager": "operator",
              "labels": [
                [
                  "role",
                  "router"
                ]
              ]
            },
            {
              "manager": "tenant",
              "name": "ws-4"
            },
            {
              "manager": "tenant",
              "labels": [
                [
                  "role",
                  "reviewer"
                ]
              ]
            }
          ]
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
          "name": "images",
          "to": {
            "namespace": "registry"
          }
        },
        {
          "name": "public",
          "to": {
            "pod": "router",
            "listener": "public"
          }
        },
        {
          "name": "site",
          "to": {
            "listeners": "site"
          }
        }
      ],
      "containers": [
        "tree",
        "workspace"
      ],
      "address": null
    }
    "#);
    assert_eq!(
        Pod::read(&bytes, &"yaac".parse()?, &"ws-3".parse()?)?,
        workspace
    );

    // A pod with no netshim has no egress proxy, listener, or upstream. An
    // `internet` pod has an address.
    let proxy = Pod::new(PodParts {
        run: Run {
            namespace: "yaac".parse()?,
            pod: "proxy".parse()?,
            number: RunNumber::new(7),
        },
        manager: Manager::Operator,
        labels: labels(&[])?,
        netshim: None,
        egress_proxy: None,
        listeners: Vec::new(),
        upstreams: Vec::new(),
        containers: vec!["proxy".parse()?],
        address: Some(Ipv4Addr::new(10, 250, 0, 3)),
    })?;
    let bytes = proxy.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "run_number": "7",
      "namespace": "yaac",
      "pod": "proxy",
      "manager": "operator",
      "labels": [],
      "netshim_wire_format": null,
      "egress_proxy": null,
      "listeners": [],
      "upstreams": [],
      "containers": [
        "proxy"
      ],
      "address": "10.250.0.3"
    }
    "#);
    assert_eq!(
        Pod::read(&bytes, &"yaac".parse()?, &"proxy".parse()?)?,
        proxy
    );

    let mut parts = proxy.into_parts();
    parts.labels = labels(&[("note", &"a".repeat(256 * 1024))])?;
    assert_snapshot!(format!("{:?}", Pod::new(parts)?.write()), @"Err(Length { length: 262459, maximum: 262144 })");
    Ok(())
}

/// The reader refuses a pod's file that says anything pamird could not have
/// written, and one cut short at any byte. Where it can read the run number,
/// it gives it, so that the relay answers that run as failed.
#[test]
fn pods_files_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let bytes = workspace()?.write()?;
    let namespace: Namespace = "yaac".parse()?;
    let pod: PodName = "ws-3".parse()?;
    let read = |bytes: &[u8]| Pod::read(bytes, &namespace, &pod);
    assert_snapshot!(each_field_added_and_removed(&bytes, read)?, @"
    /surprise added: refused
    /address removed: refused
    /containers removed: refused
    /egress_proxy removed: refused
    /labels removed: refused
    /listeners removed: refused
    /manager removed: refused
    /namespace removed: refused
    /netshim_wire_format removed: refused
    /pod removed: refused
    /run_number removed: refused
    /upstreams removed: refused
    /version removed: malformed
    /egress_proxy/surprise added: refused
    /egress_proxy/listener removed: refused
    /egress_proxy/pod removed: refused
    /listeners/0/surprise added: refused
    /listeners/0/callers removed: refused
    /listeners/0/form removed: refused
    /listeners/0/name removed: refused
    /listeners/0/callers/0/surprise added: refused
    /listeners/0/callers/0/manager removed: refused
    /listeners/0/callers/0/name removed: refused
    /listeners/1/surprise added: refused
    /listeners/1/callers removed: refused
    /listeners/1/form removed: refused
    /listeners/1/name removed: refused
    /listeners/1/callers/0/surprise added: refused
    /listeners/1/callers/0/labels removed: refused
    /listeners/1/callers/0/manager removed: refused
    /listeners/1/callers/1/surprise added: refused
    /listeners/1/callers/1/manager removed: refused
    /listeners/1/callers/1/name removed: refused
    /listeners/1/callers/2/surprise added: refused
    /listeners/1/callers/2/labels removed: refused
    /listeners/1/callers/2/manager removed: refused
    /upstreams/0/surprise added: refused
    /upstreams/0/name removed: refused
    /upstreams/0/to removed: refused
    /upstreams/0/to/surprise added: refused
    /upstreams/0/to/namespace removed: refused
    /upstreams/1/surprise added: refused
    /upstreams/1/name removed: refused
    /upstreams/1/to removed: refused
    /upstreams/1/to/surprise added: refused
    /upstreams/1/to/namespace removed: refused
    /upstreams/2/surprise added: refused
    /upstreams/2/name removed: refused
    /upstreams/2/to removed: refused
    /upstreams/2/to/surprise added: refused
    /upstreams/2/to/listener removed: refused
    /upstreams/2/to/pod removed: refused
    /upstreams/3/surprise added: refused
    /upstreams/3/name removed: refused
    /upstreams/3/to removed: refused
    /upstreams/3/to/surprise added: refused
    /upstreams/3/to/listeners removed: refused
    ");

    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "a name that does not parse",
            changed(&bytes, "/containers/0", json!("Tree"))?,
        ),
        (
            "a socket's name reserved for Pamir",
            changed(&bytes, "/listeners/0/name", json!("ingress"))?,
        ),
        (
            "a listener and an upstream under one name",
            changed(&bytes, "/upstreams/3/name", json!("stream"))?,
        ),
        (
            "a label's key twice",
            changed(&bytes, "/labels", json!([["role", "a"], ["role", "b"]]))?,
        ),
        (
            "a set out of order",
            changed(&bytes, "/containers", json!(["workspace", "tree"]))?,
        ),
        (
            "a number with a fraction",
            changed(&bytes, "/netshim_wire_format", json!(1.5))?,
        ),
        (
            "an egress proxy with no netshim",
            changed(&bytes, "/netshim_wire_format", json!(null))?,
        ),
        (
            "only listeners with no netshim",
            changed(
                &changed(
                    &changed(&bytes, "/netshim_wire_format", json!(null))?,
                    "/egress_proxy",
                    json!(null),
                )?,
                "/upstreams",
                json!([]),
            )?,
        ),
        (
            "only upstreams with no netshim",
            changed(
                &changed(
                    &changed(&bytes, "/netshim_wire_format", json!(null))?,
                    "/egress_proxy",
                    json!(null),
                )?,
                "/listeners",
                json!([]),
            )?,
        ),
        (
            "an egress proxy that is the pod itself",
            changed(&bytes, "/egress_proxy/pod", json!("ws-3"))?,
        ),
        (
            "an upstream that is the pod itself",
            changed(&bytes, "/upstreams/2/to/pod", json!("ws-3"))?,
        ),
        (
            "a caller by no label",
            changed(&bytes, "/listeners/1/callers/0/labels", json!([]))?,
        ),
        (
            "a caller by a name and by labels",
            changed(
                &bytes,
                "/listeners/0/callers/0",
                json!({"manager": "operator", "name": "server", "labels": [["role", "a"]]}),
            )?,
        ),
        (
            "a caller with labels given as null",
            changed(
                &bytes,
                "/listeners/0/callers/0",
                json!({"manager": "operator", "name": "server", "labels": null}),
            )?,
        ),
        (
            "an object given as a list",
            changed(&bytes, "/egress_proxy", json!(["proxy", "egress-in"]))?,
        ),
        (
            "a run number with a 0 ahead",
            changed(&bytes, "/run_number", json!("0184"))?,
        ),
        (
            "another namespace's file",
            changed(&bytes, "/namespace", json!("test-1"))?,
        ),
        (
            "another pod's file",
            changed(&bytes, "/pod", json!("ws-4"))?,
        ),
        ("version 2", changed(&bytes, "/version", json!(2))?),
        ("version 0", changed(&bytes, "/version", json!(0))?),
        (
            "a container twice",
            changed(&bytes, "/containers", json!(["tree", "tree"]))?,
        ),
        (
            "a caller twice",
            changed(
                &bytes,
                "/listeners/1/callers",
                json!([
                    {"manager": "tenant", "name": "ws-4"},
                    {"manager": "tenant", "name": "ws-4"},
                ]),
            )?,
        ),
        (
            "a caller by neither a name nor labels",
            changed(
                &bytes,
                "/listeners/0/callers/0",
                json!({"manager": "operator"}),
            )?,
        ),
        (
            "a caller's manager twice",
            String::from_utf8(bytes.clone())?
                .replacen(
                    r#""manager": "operator""#,
                    r#""manager": "tenant", "manager": "operator""#,
                    1,
                )
                .into_bytes(),
        ),
        (
            "an upstream to a socket of the namespace and to listeners",
            changed(
                &bytes,
                "/upstreams/0/to",
                json!({"namespace": "api", "listeners": "site"}),
            )?,
        ),
        (
            "more than a pod's file may be",
            [bytes.as_slice(), &[b' '; Pod::MAXIMUM_LENGTH]].concat(),
        ),
        (
            "two run numbers",
            br#"{"version": 1, "run_number": "1", "run_number": "2", "namespace": "yaac", "pod": "ws-3"}"#
                .to_vec(),
        ),
        ("not JSON", b"{pod}".to_vec()),
        ("bytes after the object", [bytes.as_slice(), b"{}"].concat()),
    ] {
        writeln!(outcomes, "{what}: {:?}", read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    a name that does not parse: Err(Refused { run_number: Some(RunNumber(184)), reason: "`containers` \"Tree\": a name of this kind has 1 to 63 lowercase letters, digits, and `-`, and begins and ends with a letter or a digit" })
    a socket's name reserved for Pamir: Err(Refused { run_number: Some(RunNumber(184)), reason: "`listeners` \"ingress\": the name is reserved for Pamir's own use" })
    a listener and an upstream under one name: Err(Refused { run_number: Some(RunNumber(184)), reason: "`listeners and upstreams` holds `stream` twice" })
    a label's key twice: Err(Refused { run_number: Some(RunNumber(184)), reason: "`labels` holds `role` twice" })
    a set out of order: Err(Refused { run_number: Some(RunNumber(184)), reason: "a field is not written as this version writes it" })
    a number with a fraction: Err(Refused { run_number: Some(RunNumber(184)), reason: "invalid type: floating point `1.5`, expected u8 at line 63 column 28" })
    an egress proxy with no netshim: Err(Refused { run_number: Some(RunNumber(184)), reason: "a pod with no netshim has an egress proxy, a listener, or an upstream" })
    only listeners with no netshim: Err(Refused { run_number: Some(RunNumber(184)), reason: "a pod with no netshim has an egress proxy, a listener, or an upstream" })
    only upstreams with no netshim: Err(Refused { run_number: Some(RunNumber(184)), reason: "a pod with no netshim has an egress proxy, a listener, or an upstream" })
    an egress proxy that is the pod itself: Err(Refused { run_number: Some(RunNumber(184)), reason: "a pod's egress proxy or upstream leads to the pod itself" })
    an upstream that is the pod itself: Err(Refused { run_number: Some(RunNumber(184)), reason: "a pod's egress proxy or upstream leads to the pod itself" })
    a caller by no label: Err(Refused { run_number: Some(RunNumber(184)), reason: "a caller by label names no label" })
    a caller by a name and by labels: Err(Refused { run_number: Some(RunNumber(184)), reason: "an entry of `callers` names one pod or a set of labels" })
    a caller with labels given as null: Err(Refused { run_number: Some(RunNumber(184)), reason: "a field is not written as this version writes it" })
    an object given as a list: Err(Refused { run_number: Some(RunNumber(184)), reason: "a field is not written as this version writes it" })
    a run number with a 0 ahead: Err(Refused { run_number: None, reason: "`run_number` \"0184\": a run number is a count in decimal digits, with no 0 ahead of the others, that fits in 64 bits" })
    another namespace's file: Err(Refused { run_number: Some(RunNumber(184)), reason: "the file is for pod test-1.ws-3, and its name is for pod yaac.ws-3" })
    another pod's file: Err(Refused { run_number: Some(RunNumber(184)), reason: "the file is for pod yaac.ws-4, and its name is for pod yaac.ws-3" })
    version 2: Err(Version { found: 2, read: 1 })
    version 0: Err(Version { found: 0, read: 1 })
    a container twice: Err(Refused { run_number: Some(RunNumber(184)), reason: "`containers` holds `tree` twice" })
    a caller twice: Err(Refused { run_number: Some(RunNumber(184)), reason: "`callers` holds `the tenant pod ws-4` twice" })
    a caller by neither a name nor labels: Err(Refused { run_number: Some(RunNumber(184)), reason: "an entry of `callers` names one pod or a set of labels" })
    a caller's manager twice: Err(Refused { run_number: Some(RunNumber(184)), reason: "duplicate field `manager` at line 28 column 40" })
    an upstream to a socket of the namespace and to listeners: Err(Refused { run_number: Some(RunNumber(184)), reason: "an upstream leads to one pod's listener, to every listener of a name, or to one of the namespace's sockets" })
    more than a pod's file may be: Err(Malformed { reason: "the file is 263588 bytes, and a file of its kind is at most 262144" })
    two run numbers: Err(Refused { run_number: None, reason: "duplicate field `run_number` at line 1 column 46" })
    not JSON: Err(Malformed { reason: "key must be a string at line 1 column 2" })
    bytes after the object: Err(Malformed { reason: "trailing characters at line 95 column 1" })
    "#);

    cut_at_every_length(&bytes, read)?;
    Ok(())
}
