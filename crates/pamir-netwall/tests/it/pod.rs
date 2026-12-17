use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netlink_messages::route::Link;
use pamir_netwall::{pod_veth, veth_name};

/// A veth's name is `pmr` and twelve hex digits of a SHA-256 of the
/// namespace and the pod's name, so two pods whose names differ only in where
/// a `-` falls get two names, and every name fits 15 characters.
#[test]
fn names_a_pods_veth() -> Result<(), Box<dyn Error>> {
    let mut names = String::new();
    for (namespace, pod) in [("web", "proxy"), ("a-b", "c"), ("a", "b-c")] {
        let name = veth_name(&namespace.parse()?, &pod.parse()?);
        assert_eq!(name.len(), 15);
        writeln!(names, "{namespace} {pod}: {name}")?;
    }
    assert_snapshot!(names, @"
    web proxy: pmr78d2b9e1b95e
    a-b c: pmr4e84717d75bd
    a b-c: pmrb88f83c840ab
    ");
    Ok(())
}

/// A pod's veth is a veth named `pmr` and twelve hex digits. A name one
/// digit short, a name of other characters, and a device of another kind
/// with a pod's name are not, so install counts none of them as a pod's veth.
#[test]
fn tells_a_pods_veth() -> Result<(), Box<dyn Error>> {
    let mut told = String::new();
    for (name, kind) in [
        ("pmr0a1b2c3d4e5f", "veth"),
        ("pmr0a1b2c3d4e5", "veth"),
        ("pmrzzzzzzzzzzzz", "veth"),
        ("pmr0a1b2c3d4e5f", "dummy"),
    ] {
        let link = Link {
            index: 7,
            name: name.to_owned(),
            up: true,
            running: true,
            kind: Some(kind.to_owned()),
            peer: None,
        };
        writeln!(told, "{name} {kind}: {}", pod_veth(&link))?;
    }
    assert_snapshot!(told, @"
    pmr0a1b2c3d4e5f veth: true
    pmr0a1b2c3d4e5 veth: false
    pmrzzzzzzzzzzzz veth: false
    pmr0a1b2c3d4e5f dummy: false
    ");
    Ok(())
}
