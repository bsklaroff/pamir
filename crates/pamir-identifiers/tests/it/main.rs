//! Integration tests of `pamir-identifiers`, through the interface every
//! program uses to read names.

use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_identifiers::{
    ContainerName, HostPath, Hostname, Namespace, NamespaceSocket, PodName, Printer, Run,
    RunNumber, SocketName, Stream,
};

/// A name must be a DNS label, so it cannot lead a path astray.
#[test]
fn a_name_is_a_dns_label() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in ["a", "ws-3", "", "a/b", "..", "Ws-3", "a_b", "-a", "a-", "é"] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<PodName>())?;
    }
    writeln!(
        outcomes,
        "63: {}",
        "n".repeat(63).parse::<PodName>().is_ok()
    )?;
    writeln!(outcomes, "64: {:?}", "n".repeat(64).parse::<PodName>())?;
    writeln!(
        outcomes,
        "29: {}",
        "s".repeat(29).parse::<SocketName>().is_ok()
    )?;
    writeln!(outcomes, "30: {:?}", "s".repeat(30).parse::<SocketName>())?;
    assert_snapshot!(outcomes, @r#"
    "a": Ok(PodName("a"))
    "ws-3": Ok(PodName("ws-3"))
    "": Err(Invalid { maximum: 63 })
    "a/b": Err(Invalid { maximum: 63 })
    "..": Err(Invalid { maximum: 63 })
    "Ws-3": Err(Invalid { maximum: 63 })
    "a_b": Err(Invalid { maximum: 63 })
    "-a": Err(Invalid { maximum: 63 })
    "a-": Err(Invalid { maximum: 63 })
    "é": Err(Invalid { maximum: 63 })
    63: true
    64: Err(Invalid { maximum: 63 })
    29: true
    30: Err(Invalid { maximum: 29 })
    "#);
    Ok(())
}

/// A name reserved for one kind of name is still allowed for the others.
#[test]
fn each_kind_keeps_its_own_names() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in ["ingress", "egress", "netshim"] {
        writeln!(outcomes, "socket {text}: {:?}", text.parse::<SocketName>())?;
        writeln!(
            outcomes,
            "container {text}: {:?}",
            text.parse::<ContainerName>()
        )?;
    }
    writeln!(outcomes, "{}", "system".parse::<Namespace>()?.is_system())?;
    writeln!(outcomes, "{}", "web".parse::<Namespace>()?.is_system())?;
    assert_snapshot!(outcomes, @r#"
    socket ingress: Err(Reserved)
    container ingress: Ok(ContainerName("ingress"))
    socket egress: Err(Reserved)
    container egress: Ok(ContainerName("egress"))
    socket netshim: Ok(SocketName("netshim"))
    container netshim: Err(Reserved)
    true
    false
    "#);
    Ok(())
}

/// A namespace's name has no two hyphens in a row, since containerd refuses
/// the namespace `pamir-a--b`. No other kind of name reaches containerd.
#[test]
fn a_namespace_has_no_two_hyphens_in_a_row() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in ["a-b", "a--b"] {
        writeln!(
            outcomes,
            "namespace {text}: {:?}",
            text.parse::<Namespace>()
        )?;
        writeln!(outcomes, "pod {text}: {:?}", text.parse::<PodName>())?;
    }
    assert_snapshot!(outcomes, @r#"
    namespace a-b: Ok(Namespace("a-b"))
    pod a-b: Ok(PodName("a-b"))
    namespace a--b: Err(Hyphens)
    pod a--b: Ok(PodName("a--b"))
    "#);
    Ok(())
}

/// A looked-up name is what a DNS query carries, lowercased. A name that a
/// dialer would read as an IPv4 address is refused, since an egress proxy's
/// list would read it as a name. So is a name a program would read as an
/// option.
#[test]
fn a_looked_up_name_is_labels_joined_by_dots() -> Result<(), Box<dyn Error>> {
    let label = "l".repeat(63);
    let longest = format!("{label}.{label}.{label}.{}", "l".repeat(61));
    let mut outcomes = String::new();
    for text in [
        "db",
        "_acme-challenge.example.com",
        "",
        "Example.com",
        "example.com.",
        "example..com",
        "example.com/path",
        "1.example",
        "169.254.169.254",
        "127.1",
        "0x7f000001",
        "0x1.com",
        "2130706433",
        "--help",
        "-v.example",
        "a.-b",
    ] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<Hostname>())?;
    }
    writeln!(outcomes, "253: {}", longest.parse::<Hostname>().is_ok())?;
    writeln!(
        outcomes,
        "254: {:?}",
        format!("{longest}l").parse::<Hostname>()
    )?;
    writeln!(
        outcomes,
        "a label of 64: {:?}",
        format!("{label}l.com").parse::<Hostname>()
    )?;
    assert_snapshot!(outcomes, @r#"
    "db": Ok(Hostname("db"))
    "_acme-challenge.example.com": Ok(Hostname("_acme-challenge.example.com"))
    "": Err(HostnameError)
    "Example.com": Err(HostnameError)
    "example.com.": Err(HostnameError)
    "example..com": Err(HostnameError)
    "example.com/path": Err(HostnameError)
    "1.example": Ok(Hostname("1.example"))
    "169.254.169.254": Err(HostnameError)
    "127.1": Err(HostnameError)
    "0x7f000001": Err(HostnameError)
    "0x1.com": Ok(Hostname("0x1.com"))
    "2130706433": Err(HostnameError)
    "--help": Err(HostnameError)
    "-v.example": Err(HostnameError)
    "a.-b": Ok(Hostname("a.-b"))
    253: true
    254: Err(HostnameError)
    a label of 64: Err(HostnameError)
    "#);
    Ok(())
}

/// A host path names one place: absolute, with no empty part, no `.`, and no
/// `..`, so that a path under a prefix lies under it on the host. A path that
/// shares only the start of a prefix's last part is not under it.
#[test]
fn a_host_path_names_one_place() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "/srv/shop",
        "/",
        "",
        "srv/shop",
        "/srv/shop/",
        "/srv//shop",
        "/srv/./shop",
        "/srv/shop/../../etc",
        "/srv/shop/..data",
        "/srv/sh\0op",
    ] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<HostPath>())?;
    }
    let longest = format!("/{}", "l".repeat(HostPath::MAXIMUM_LENGTH - 1));
    writeln!(outcomes, "4095: {}", longest.parse::<HostPath>().is_ok())?;
    writeln!(
        outcomes,
        "4096: {:?}",
        format!("{longest}l").parse::<HostPath>()
    )?;
    let prefix: HostPath = "/srv/shop".parse()?;
    for text in ["/srv/shop", "/srv/shop/data", "/srv/shopping", "/srv"] {
        writeln!(
            outcomes,
            "{text} under /srv/shop: {}",
            text.parse::<HostPath>()?.starts_with(&prefix)
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    "/srv/shop": Ok(HostPath("/srv/shop"))
    "/": Ok(HostPath("/"))
    "": Err(HostPathError)
    "srv/shop": Err(HostPathError)
    "/srv/shop/": Err(HostPathError)
    "/srv//shop": Err(HostPathError)
    "/srv/./shop": Err(HostPathError)
    "/srv/shop/../../etc": Err(HostPathError)
    "/srv/shop/..data": Ok(HostPath("/srv/shop/..data"))
    "/srv/sh\0op": Err(HostPathError)
    4095: true
    4096: Err(HostPathError)
    /srv/shop under /srv/shop: true
    /srv/shop/data under /srv/shop: true
    /srv/shopping under /srv/shop: false
    /srv under /srv/shop: false
    "#);
    Ok(())
}

/// A run prints as its three parts joined by dots, and two pods whose names
/// differ only in where a `-` falls have two names. Each printer has a FIFO for
/// each stream, and a namespace two sockets.
#[test]
fn a_runs_things_are_named_for_it() -> Result<(), Box<dyn Error>> {
    let mut names = String::new();
    for (namespace, pod, number) in [
        ("web", "ws-3", 184),
        ("a-b", "c", 0),
        ("a", "b-c", u64::MAX),
    ] {
        let run = Run {
            namespace: namespace.parse()?,
            pod: pod.parse()?,
            number: RunNumber::new(number),
        };
        writeln!(names, "{run}")?;
    }
    for (printer, stream) in [
        (Printer::Container("app".parse()?), Stream::Output),
        (Printer::Container("app".parse()?), Stream::Errors),
        (Printer::Netshim, Stream::Output),
    ] {
        writeln!(names, "{}", printer.fifo(stream))?;
    }
    for socket in [NamespaceSocket::Api, NamespaceSocket::Registry] {
        writeln!(names, "{}", socket.file())?;
    }
    assert_snapshot!(names, @"
    web.ws-3.184
    a-b.c.0
    a.b-c.18446744073709551615
    app.stdout
    app.stderr
    netshim.stdout
    api.sock
    registry.sock
    ");
    Ok(())
}

/// A run number is written one way: in decimal digits, with no 0 ahead of the
/// others.
#[test]
fn a_run_number_reads_one_way() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "0",
        "184",
        "18446744073709551615",
        "18446744073709551616",
        "0184",
        "+1",
        "",
        "é",
    ] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<RunNumber>())?;
    }
    assert_snapshot!(outcomes, @r#"
    "0": Ok(RunNumber(0))
    "184": Ok(RunNumber(184))
    "18446744073709551615": Ok(RunNumber(18446744073709551615))
    "18446744073709551616": Err(RunNumberError)
    "0184": Err(RunNumberError)
    "+1": Err(RunNumberError)
    "": Err(RunNumberError)
    "é": Err(RunNumberError)
    "#);
    Ok(())
}
