//! The relay's answers, which pamird reads as root from a program no one
//! trusts.

use std::{
    error::Error,
    fmt::{Debug, Write},
};

use insta::assert_snapshot;
use pamir_identifiers::RunNumber;
use pamir_relay_api::{
    ConnectionLimits, Machine, MachineAnswer, OutputLimits, PortTarget, PublishedPort, Reason,
    RunStatus, ShapeError, Status, Unbound, schema,
};

fn machine(generation: u64) -> Result<Machine, Box<dyn Error>> {
    Ok(Machine::new(
        generation,
        ["5000", "5002"]
            .into_iter()
            .map(|port| {
                Ok(PublishedPort {
                    address: "127.0.0.1".parse()?,
                    port: port.parse()?,
                    namespace: "shop".parse()?,
                    to: PortTarget::Registry,
                })
            })
            .collect::<Result<_, Box<dyn Error>>>()?,
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?)
}

/// Each status of a run reads back. One whose state is not given is refused,
/// and so is a reason that is empty, too long, or not printable ASCII, whatever
/// the text would do to root's log. A refusal says which check failed, and
/// nothing of the text.
#[test]
fn a_runs_status_reads_back() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    for status in [
        Status::Applied,
        Status::NetshimReady,
        Status::Failed(Reason::new("no directory".to_owned())?),
    ] {
        let status = RunStatus {
            run: RunNumber::new(184),
            status,
        };
        let message = schema::RunStatus::from(&status);
        writeln!(seen, "{message:?}")?;
        assert_eq!(RunStatus::try_from(message)?, status);
    }
    let failed = |reason: String| schema::RunStatus {
        run_number: 184,
        state: Some(schema::run_status::State::Failed(schema::Failed { reason })),
    };
    for (case, message) in [
        (
            "no state",
            schema::RunStatus {
                run_number: 184,
                state: None,
            },
        ),
        ("an empty reason", failed(String::new())),
        (
            "no run",
            schema::RunStatus {
                run_number: 0,
                state: Some(schema::run_status::State::Applied(schema::Applied {})),
            },
        ),
        ("a reason of 1,024 bytes", failed("r".repeat(1024))),
        ("a reason of 1,025 bytes", failed("r".repeat(1025))),
        ("a line of the relay's own", failed("a\n<3>b".to_owned())),
        ("a terminal's escape", failed("\u{1b}[2J".to_owned())),
        ("text from right to left", failed("\u{202e}a".to_owned())),
    ] {
        writeln!(seen, "{case}: {}", outcome(RunStatus::try_from(message)))?;
    }
    assert_snapshot!(seen, @r#"
    RunStatus { run_number: 184, state: Some(Applied(Applied)) }
    RunStatus { run_number: 184, state: Some(NetshimReady(NetshimReady)) }
    RunStatus { run_number: 184, state: Some(Failed(Failed { reason: "no directory" })) }
    no state: `state` is not given
    an empty reason: a reason has 1 to 1024 bytes, each printable ASCII
    no run: `run_number` is not given
    a reason of 1,024 bytes: RunStatus { run: RunNumber(184), status: Failed(Reason("rrrr
    a reason of 1,025 bytes: a reason has 1 to 1024 bytes, each printable ASCII
    a line of the relay's own: a reason has 1 to 1024 bytes, each printable ASCII
    a terminal's escape: a reason has 1 to 1024 bytes, each printable ASCII
    text from right to left: a reason has 1 to 1024 bytes, each printable ASCII
    "#);
    Ok(())
}

/// The relay makes any text a reason: what is not printable ASCII is escaped,
/// and a text that is then too long is cut between two characters.
#[test]
fn any_text_makes_a_reason() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    for text in ["plain", "a\nb\u{202e}é", ""] {
        writeln!(seen, "{text:?}: {}", Reason::lossy(text))?;
    }
    for text in ["r".repeat(1024), "r".repeat(1025), "é".repeat(1024)] {
        let reason = Reason::lossy(&text);
        writeln!(
            seen,
            "{} bytes: {} bytes, ending {:?}, taken: {}",
            text.len(),
            reason.as_str().len(),
            &reason.as_str()[reason.as_str().len() - 9..],
            Reason::new(reason.as_str().to_owned()).is_ok()
        )?;
    }
    assert_snapshot!(seen, @r#"
    "plain": plain
    "a\nb\u{202e}é": a\u{a}b\u{202e}\u{e9}
    "": no reason was given
    1024 bytes: 1024 bytes, ending "rrrrrrrrr", taken: true
    1025 bytes: 1024 bytes, ending "rrrrrr...", taken: true
    2048 bytes: 1023 bytes, ending "\\u{e9}...", taken: true
    "#);
    Ok(())
}

/// An answer to the machine reads back against the machine it answers. One that
/// names a port the machine does not publish, a port twice, or what is no port
/// is refused.
#[test]
fn an_answer_is_read_against_its_machine() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let asked = machine(7)?;
    let answer = MachineAnswer::new(
        &asked,
        vec![Unbound {
            address: "127.0.0.1".parse()?,
            port: "5000".parse()?,
            reason: Reason::new("the address is in use".to_owned())?,
        }],
    )?;
    let message = schema::MachineStatus::from(&answer);
    writeln!(seen, "{message:#?}")?;
    assert_eq!(MachineAnswer::read(message.clone(), &asked)?, answer);
    let port = message.unbound[0].clone();
    let with = |generation: u64, unbound: Vec<schema::UnboundPort>| schema::MachineStatus {
        generation,
        unbound,
    };
    for (case, message) in [
        ("every port bound", with(7, Vec::new())),
        (
            "a port that is not published",
            with(
                7,
                vec![schema::UnboundPort {
                    port: 5001,
                    ..port.clone()
                }],
            ),
        ),
        ("a port twice", with(7, vec![port.clone(), port.clone()])),
        (
            "more ports than are published",
            with(7, vec![port.clone(), port.clone(), port.clone()]),
        ),
        (
            "an address that is none",
            with(
                7,
                vec![schema::UnboundPort {
                    address: "\u{1b}[2J".to_owned(),
                    ..port.clone()
                }],
            ),
        ),
        (
            "port 65,536",
            with(
                7,
                vec![schema::UnboundPort {
                    port: 65_536,
                    ..port.clone()
                }],
            ),
        ),
        (
            "a reason that is none",
            with(
                7,
                vec![schema::UnboundPort {
                    reason: String::new(),
                    ..port
                }],
            ),
        ),
    ] {
        let read = MachineAnswer::read(message, &asked)
            .map(|answer| format!("{} ports unbound", answer.unbound().len()));
        writeln!(seen, "{case}: {}", outcome(read))?;
    }
    assert_snapshot!(seen, @r#"
    MachineStatus {
        generation: 7,
        unbound: [
            UnboundPort {
                address: "127.0.0.1",
                port: 5000,
                reason: "the address is in use",
            },
        ],
    }
    every port bound: "0 ports unbound"
    a port that is not published: `unbound` names a port that the machine does not publish
    a port twice: `unbound` holds `127.0.0.1:5000` twice
    more ports than are published: `unbound` names a port that the machine does not publish
    an address that is none: `unbound.address` does not read
    port 65,536: `unbound.port` does not read
    a reason that is none: a reason has 1 to 1024 bytes, each printable ASCII
    "#);
    Ok(())
}

fn outcome<T: Debug>(read: Result<T, ShapeError>) -> String {
    read.map_or_else(
        |error| error.to_string(),
        |value| {
            let mut value = format!("{value:?}");
            value.truncate(60);
            value
        },
    )
}
