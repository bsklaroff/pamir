use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_state_files::{Run, RunNumber, registry, relay, status};

/// A file's name is its kind, then its names, joined by dots, then `.json`.
/// Each name prints and reads back, and two pods whose names differ only in
/// where a `-` falls have two files.
#[test]
fn a_files_name_reads_back() -> Result<(), Box<dyn Error>> {
    let mut printed = String::new();
    for name in [
        relay::Name::Pod {
            namespace: "a-b".parse()?,
            pod: "c".parse()?,
        },
        relay::Name::Pod {
            namespace: "a".parse()?,
            pod: "b-c".parse()?,
        },
        relay::Name::Pod {
            namespace: "yaac".parse()?,
            pod: "json".parse()?,
        },
        relay::Name::Namespace("machine".parse()?),
        relay::Name::Machine,
    ] {
        writeln!(printed, "relay: {name}")?;
        assert_eq!(name.to_string().parse::<relay::Name>()?, name);
    }
    for name in [
        registry::Name::Namespace("machine".parse()?),
        registry::Name::Machine,
    ] {
        writeln!(printed, "registry: {name}")?;
        assert_eq!(name.to_string().parse::<registry::Name>()?, name);
    }
    for name in [
        status::Name::Pod(Run {
            namespace: "yaac".parse()?,
            pod: "ws-3".parse()?,
            number: RunNumber::new(0),
        }),
        status::Name::Pod(Run {
            namespace: "yaac".parse()?,
            pod: "ws-3".parse()?,
            number: RunNumber::new(u64::MAX),
        }),
        status::Name::Machine,
    ] {
        writeln!(printed, "status: {name}")?;
        assert_eq!(name.to_string().parse::<status::Name>()?, name);
    }
    assert_snapshot!(printed, @"
    relay: pod.a-b.c.json
    relay: pod.a.b-c.json
    relay: pod.yaac.json.json
    relay: namespace.machine.json
    relay: machine.json
    registry: namespace.machine.json
    registry: machine.json
    status: pod.yaac.ws-3.0.json
    status: pod.yaac.ws-3.18446744073709551615.json
    status: machine.json
    ");
    Ok(())
}

/// Each directory reads only its own kinds of name, each with as many names
/// as the kind has. A name being written begins with `.`, and no kind does.
#[test]
fn names_no_directory_reads() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "pod.yaac.ws-3.json",
        "pod.yaac.ws-3.184.json",
        "namespace.yaac.json",
        "machine.json",
        ".pod.yaac.ws-3.json",
        "pod.yaac.ws-3",
        "pod.yaac.json",
        "pod.yaac.ws-3.184.1.json",
        "namespace.yaac.ws-3.json",
        "socket.yaac.json",
        "pod.Yaac.ws-3.json",
        &format!("pod.yaac.{}.json", "p".repeat(64)),
        "pod.yaac.ws-3.0184.json",
        "pod.yaac.ws-3.18446744073709551616.json",
    ] {
        writeln!(
            outcomes,
            "{text:?}\n  relay {:?}\n  registry {:?}\n  status {:?}",
            text.parse::<relay::Name>(),
            text.parse::<registry::Name>(),
            text.parse::<status::Name>(),
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    "pod.yaac.ws-3.json"
      relay Ok(Pod { namespace: Namespace("yaac"), pod: PodName("ws-3") })
      registry Err(Kind)
      status Err(Count)
    "pod.yaac.ws-3.184.json"
      relay Err(Count)
      registry Err(Kind)
      status Ok(Pod(Run { namespace: Namespace("yaac"), pod: PodName("ws-3"), number: RunNumber(184) }))
    "namespace.yaac.json"
      relay Ok(Namespace(Namespace("yaac")))
      registry Ok(Namespace(Namespace("yaac")))
      status Err(Kind)
    "machine.json"
      relay Ok(Machine)
      registry Ok(Machine)
      status Ok(Machine)
    ".pod.yaac.ws-3.json"
      relay Err(Kind)
      registry Err(Kind)
      status Err(Kind)
    "pod.yaac.ws-3"
      relay Err(Ending)
      registry Err(Ending)
      status Err(Ending)
    "pod.yaac.json"
      relay Err(Count)
      registry Err(Kind)
      status Err(Count)
    "pod.yaac.ws-3.184.1.json"
      relay Err(Count)
      registry Err(Kind)
      status Err(Count)
    "namespace.yaac.ws-3.json"
      relay Err(Count)
      registry Err(Count)
      status Err(Kind)
    "socket.yaac.json"
      relay Err(Kind)
      registry Err(Kind)
      status Err(Kind)
    "pod.Yaac.ws-3.json"
      relay Err(Name(Invalid { maximum: 63 }))
      registry Err(Kind)
      status Err(Count)
    "pod.yaac.pppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppp.json"
      relay Err(Name(Invalid { maximum: 63 }))
      registry Err(Kind)
      status Err(Count)
    "pod.yaac.ws-3.0184.json"
      relay Err(Count)
      registry Err(Kind)
      status Err(RunNumber(RunNumberError))
    "pod.yaac.ws-3.18446744073709551616.json"
      relay Err(Count)
      registry Err(Kind)
      status Err(RunNumber(RunNumberError))
    "#);
    Ok(())
}
