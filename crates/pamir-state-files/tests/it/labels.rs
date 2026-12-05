use std::{error::Error, fmt::Write};

use insta::assert_snapshot;

use crate::labels;

/// A caller list's entry by label admits a pod whose labels carry every label
/// of the entry, each with its value. This is the one decision the crate
/// makes about labels, and the relay makes it for every connection a pod
/// opens to a socket whose list names callers by label.
#[test]
fn a_pods_labels_carry_an_entry() -> Result<(), Box<dyn Error>> {
    let pod = labels(&[("role", "workspace"), ("project", "atlas")])?;
    let mut outcomes = String::new();
    for entry in [
        &[("role", "workspace")][..],
        &[("project", "atlas"), ("role", "workspace")],
        &[("role", "router")],
        &[("tier", "edge")],
        &[("role", "workspace"), ("tier", "edge")],
    ] {
        writeln!(outcomes, "{entry:?}: {}", pod.carries(&labels(entry)?))?;
    }
    writeln!(
        outcomes,
        "a key twice: {:?}",
        labels(&[("role", "a"), ("role", "b")])
    )?;
    assert_snapshot!(outcomes, @r#"
    [("role", "workspace")]: true
    [("project", "atlas"), ("role", "workspace")]: true
    [("role", "router")]: false
    [("tier", "edge")]: false
    [("role", "workspace"), ("tier", "edge")]: false
    a key twice: Err(Repeated { set: "labels", entry: "role" })
    "#);
    Ok(())
}
