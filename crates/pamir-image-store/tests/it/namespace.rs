use std::{collections::BTreeMap, error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_image_store::namespace::{ContainerdNamespace, NAMESPACE_LABEL, take_up};
use pamir_wire_format::name::Namespace;

/// A namespace's containerd namespace is `pamir-` and the namespace's name.
/// A containerd namespace's name reads back as Pamir's only in that form.
#[test]
fn a_containerd_namespace_is_the_prefix_and_the_name() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in ["web", "system", "a-b", "Bad", ""] {
        let made = text
            .parse::<Namespace>()
            .map(|namespace| ContainerdNamespace::from(&namespace).to_string());
        writeln!(outcomes, "{text:?}: {made:?}")?;
    }
    let longest = ContainerdNamespace::from(&"n".repeat(63).parse::<Namespace>()?);
    writeln!(outcomes, "63: {} bytes", longest.as_str().len())?;
    writeln!(
        outcomes,
        "labels: {:?}",
        ContainerdNamespace::from(&"web".parse::<Namespace>()?).labels()
    )?;
    for text in [
        "pamir-web",
        "moby",
        "pamir-",
        "pamir-Bad",
        "pamir-a--b",
        "web",
    ] {
        let read = text.parse::<ContainerdNamespace>();
        writeln!(outcomes, "{text:?}: {read:?}")?;
    }
    assert_snapshot!(outcomes, @r#"
    "web": Ok("pamir-web")
    "system": Ok("pamir-system")
    "a-b": Ok("pamir-a-b")
    "Bad": Err(Invalid { maximum: 63 })
    "": Err(Invalid { maximum: 63 })
    63: 69 bytes
    labels: {"pamir.dev/namespace": "web"}
    "pamir-web": Ok(ContainerdNamespace { namespace: Namespace("web"), text: "pamir-web" })
    "moby": Err(ContainerdNamespaceError)
    "pamir-": Err(ContainerdNamespaceError)
    "pamir-Bad": Err(ContainerdNamespaceError)
    "pamir-a--b": Err(ContainerdNamespaceError)
    "web": Err(ContainerdNamespaceError)
    "#);
    assert_eq!(
        "pamir-web".parse::<ContainerdNamespace>()?.namespace(),
        &"web".parse::<Namespace>()?
    );
    Ok(())
}

/// A containerd namespace that containerd's listing does not name is to be
/// made, and one that carries Pamir's label for this namespace is taken up.
/// Any other is refused, since a builder's first write makes a containerd
/// namespace with no label.
#[test]
fn only_a_labelled_containerd_namespace_is_taken_up() -> Result<(), Box<dyn Error>> {
    let namespace: Namespace = "web".parse()?;
    let label = |name: &str| (NAMESPACE_LABEL.to_owned(), name.to_owned());
    let other = ("example.com/owner".to_owned(), "web".to_owned());
    let mut outcomes = String::new();
    writeln!(outcomes, "absent: {:?}", take_up(&namespace, None))?;
    for labels in [
        BTreeMap::from([label("web")]),
        BTreeMap::from([label("web"), other.clone()]),
        BTreeMap::new(),
        BTreeMap::from([other]),
        BTreeMap::from([label("other")]),
        BTreeMap::from([label("")]),
    ] {
        let decision = take_up(&namespace, Some(&labels));
        writeln!(outcomes, "{labels:?}: {decision:?}")?;
    }
    assert_snapshot!(outcomes, @r#"
    absent: Make
    {"pamir.dev/namespace": "web"}: Take
    {"example.com/owner": "web", "pamir.dev/namespace": "web"}: Take
    {}: Refuse(Unlabelled)
    {"example.com/owner": "web"}: Refuse(Unlabelled)
    {"pamir.dev/namespace": "other"}: Refuse(LabelledFor("other"))
    {"pamir.dev/namespace": ""}: Refuse(LabelledFor(""))
    "#);
    Ok(())
}
