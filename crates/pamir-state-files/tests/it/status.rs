use std::{error::Error, fmt::Write, net::Ipv4Addr, str};

use insta::assert_snapshot;
use pamir_state_files::{
    relay::{self, ConnectionLimits, OutputLimits, PortTarget, PublishedPort},
    status::{Machine, MachineDigest, Reason, Status, Unbound},
};
use serde_json::{Value, json};

use crate::{changed, cut_at_every_length, each_field_added_and_removed};

/// A machine's file that publishes each of `ports` on loopback, each leading
/// to `system`'s registry.
fn published(ports: impl IntoIterator<Item = u16>) -> Result<relay::Machine, Box<dyn Error>> {
    let ports = ports
        .into_iter()
        .map(|port| {
            Ok(PublishedPort {
                address: Ipv4Addr::LOCALHOST,
                port: port.try_into()?,
                namespace: "system".parse()?,
                to: PortTarget::Registry,
            })
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    Ok(relay::Machine::new(
        ports,
        ConnectionLimits::DEFAULT,
        OutputLimits::DEFAULT,
    )?)
}

/// The exact bytes of each status a run of a pod may have, and each read
/// back. A reason of the most bytes a reason has is read back too.
#[test]
fn a_runs_status_as_bytes() -> Result<(), Box<dyn Error>> {
    let mut written = String::new();
    for status in [
        Status::Applied,
        Status::NetshimReady,
        Status::Failed(Reason::new(
            "the pod's netshim speaks version 2 of the wire format, and this relay speaks 1"
                .to_owned(),
        )?),
    ] {
        let bytes = status.write()?;
        written.push_str(str::from_utf8(&bytes)?);
        assert_eq!(Status::read(&bytes)?, status);
    }
    assert_snapshot!(written, @r#"
    {
      "version": 1,
      "state": "applied",
      "reason": null
    }
    {
      "version": 1,
      "state": "netshim-ready",
      "reason": null
    }
    {
      "version": 1,
      "state": "failed",
      "reason": "the pod's netshim speaks version 2 of the wire format, and this relay speaks 1"
    }
    "#);

    let longest = Status::Failed(Reason::new("a".repeat(Reason::MAXIMUM_LENGTH))?);
    assert_eq!(Status::read(&longest.write()?)?, longest);
    Ok(())
}

/// Any text becomes a reason: each character that is not printable ASCII is
/// escaped, and the whole is cut short at the most bytes a reason has. The
/// relay gives an error of its own as a status this way.
#[test]
fn any_text_as_a_reason() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for text in [
        "the address is in use".to_owned(),
        "in use\u{1b}[2J\nERROR pamird: a line the relay forged".to_owned(),
        "\u{202e}deliaf ton".to_owned(),
        String::new(),
    ] {
        writeln!(outcomes, "{text:?}: {:?}", Reason::lossy(&text).as_str())?;
    }
    for (what, text) in [
        ("2000 two-byte characters", "é".repeat(2000)),
        (
            "a newline where the cut falls",
            format!("{}\n", "a".repeat(1020)),
        ),
    ] {
        let reason = Reason::lossy(&text);
        let ending: String = reason.as_str().chars().rev().take(4).collect();
        writeln!(
            outcomes,
            "{what}: {} bytes, ending {:?}",
            reason.as_str().len(),
            ending.chars().rev().collect::<String>()
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    "the address is in use": "the address is in use"
    "in use\u{1b}[2J\nERROR pamird: a line the relay forged": "in use\\u{1b}[2J\\u{a}ERROR pamird: a line the relay forged"
    "\u{202e}deliaf ton": "\\u{202e}deliaf ton"
    "": "no reason was given"
    2000 two-byte characters: 1023 bytes, ending "}..."
    a newline where the cut falls: 1023 bytes, ending "a..."
    "#);
    Ok(())
}

/// The reader refuses a run's status that says anything a relay could not
/// have written, and one cut short at any byte. A refusal prints as a reason,
/// printable ASCII of at most 1,024 bytes, whatever the relay wrote, since
/// pamird logs it.
#[test]
fn runs_statuses_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let failed = Status::Failed(Reason::new("the address is in use".to_owned())?).write()?;
    assert_snapshot!(each_field_added_and_removed(&failed, Status::read)?, @"
    /surprise added: refused
    /reason removed: refused
    /state removed: refused
    /version removed: malformed
    ");

    let mut hostile: Value = serde_json::from_slice(&failed)?;
    hostile
        .as_object_mut()
        .ok_or("a status is an object")?
        .insert("\u{1b}[2J\nERROR pamird: fake".to_owned(), json!(1));
    let mut outcomes = String::new();
    for (what, bytes) in [
        (
            "failed with no reason",
            changed(&failed, "/reason", json!(null))?,
        ),
        (
            "applied with a reason",
            changed(&failed, "/state", json!("applied"))?,
        ),
        ("an empty reason", changed(&failed, "/reason", json!(""))?),
        (
            "a reason with a control character",
            changed(&failed, "/reason", json!("in use\u{1b}[2J"))?,
        ),
        (
            "a reason that turns right to left",
            changed(&failed, "/reason", json!("\u{202e}deliaf ton"))?,
        ),
        (
            "a reason with a line separator",
            changed(&failed, "/reason", json!("in use\u{2028}fake"))?,
        ),
        (
            "a reason with a zero-width space",
            changed(&failed, "/reason", json!("in\u{200b}use"))?,
        ),
        (
            "a reason with an Arabic letter mark",
            changed(&failed, "/reason", json!("in\u{61c}use"))?,
        ),
        (
            "a reason with a hidden tag character",
            changed(&failed, "/reason", json!("in use\u{e0041}"))?,
        ),
        (
            "a reason that is not ASCII",
            changed(&failed, "/reason", json!("in use \u{e9}"))?,
        ),
        (
            "a reason too long",
            changed(&failed, "/reason", json!("a".repeat(1025)))?,
        ),
        (
            "a field whose name holds control characters",
            serde_json::to_vec(&hostile)?,
        ),
        (
            "a state no version has",
            changed(&failed, "/state", json!("ready"))?,
        ),
        ("version 2", changed(&failed, "/version", json!(2))?),
        ("version 0", changed(&failed, "/version", json!(0))?),
        (
            "a version as text",
            changed(&failed, "/version", json!("1"))?,
        ),
        (
            "two versions",
            br#"{"version": 1, "version": 2, "state": "applied", "reason": null}"#.to_vec(),
        ),
        (
            "more than a status may be",
            [failed.as_slice(), &[b' '; Status::MAXIMUM_LENGTH]].concat(),
        ),
        ("not JSON", b"{applied}".to_vec()),
        ("a list", b"[1, \"applied\", null]".to_vec()),
        (
            "another version, nested deeper than JSON values may be",
            format!(
                r#"{{"version": 2, "state": {}{}}}"#,
                "[".repeat(200),
                "]".repeat(200)
            )
            .into_bytes(),
        ),
        (
            "a field given twice",
            br#"{"version": 1, "state": "applied", "state": "failed", "reason": null}"#.to_vec(),
        ),
        (
            "bytes after the object",
            br#"{"version": 1, "state": "applied", "reason": null} {}"#.to_vec(),
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", Status::read(&bytes))?;
    }
    let mut long: Value = serde_json::from_slice(&failed)?;
    long.as_object_mut()
        .ok_or("a status is an object")?
        .insert("z".repeat(3000), json!(1));
    let printed = Status::read(&serde_json::to_vec(&long)?)
        .err()
        .ok_or("a field no version has is refused")?
        .to_string();
    writeln!(
        outcomes,
        "a field whose name is 3000 bytes, printed: {} bytes, a reason: {}",
        printed.len(),
        Reason::new(printed.clone()).is_ok()
    )?;
    assert_snapshot!(outcomes, @r#"
    failed with no reason: Err(Refused { run_number: None, reason: "a status that says failed says why" })
    applied with a reason: Err(Refused { run_number: None, reason: "only a status that says failed has a reason" })
    an empty reason: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason with a control character: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason that turns right to left: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason with a line separator: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason with a zero-width space: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason with an Arabic letter mark: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason with a hidden tag character: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason that is not ASCII: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a reason too long: Err(Refused { run_number: None, reason: "a reason has 1 to 1024 bytes, each printable ASCII" })
    a field whose name holds control characters: Err(Refused { run_number: None, reason: "unknown field `\\u{1b}[2J\\u{a}ERROR pamird: fake`, expected one of `version`, `state`, `reason` at line 1 column 32" })
    a state no version has: Err(Refused { run_number: None, reason: "unknown variant `ready`, expected one of `applied`, `netshim-ready`, `failed` at line 3 column 18" })
    version 2: Err(Version { found: 2, read: 1 })
    version 0: Err(Version { found: 0, read: 1 })
    a version as text: Err(Malformed { reason: "invalid type: string \"1\", expected u64 at line 4 column 16" })
    two versions: Err(Malformed { reason: "duplicate field `version` at line 1 column 24" })
    more than a status may be: Err(Malformed { reason: "the file is 4173 bytes, and a file of its kind is at most 4096" })
    not JSON: Err(Malformed { reason: "key must be a string at line 1 column 2" })
    a list: Err(Malformed { reason: "the file is not an object" })
    another version, nested deeper than JSON values may be: Err(Version { found: 2, read: 1 })
    a field given twice: Err(Refused { run_number: None, reason: "duplicate field `state` at line 1 column 42" })
    bytes after the object: Err(Malformed { reason: "trailing characters at line 1 column 52" })
    a field whose name is 3000 bytes, printed: 1024 bytes, a reason: true
    "#);

    cut_at_every_length(&failed, Status::read)?;
    Ok(())
}

/// The exact bytes of the machine's status, listing the published ports the
/// relay could not bind, and each read back. The answer to the fullest
/// machine's file, with every port failed for a short reason, fits in a status.
#[test]
fn the_machines_status_as_bytes() -> Result<(), Box<dyn Error>> {
    let asked = published([80, 8790])?;
    let digest = MachineDigest::of(&asked.write()?);
    let machine = Machine::new(
        digest.clone(),
        vec![
            Unbound {
                address: Ipv4Addr::LOCALHOST,
                port: 8790.try_into()?,
                reason: Reason::new("the address is in use".to_owned())?,
            },
            Unbound {
                address: Ipv4Addr::LOCALHOST,
                port: 80.try_into()?,
                reason: Reason::new(
                    "a port below 1024 takes CAP_NET_BIND_SERVICE, which the relay has not"
                        .to_owned(),
                )?,
            },
        ],
    )?;
    let bytes = machine.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "machine_digest": "sha256:612bda79f554756a00198eca7c6829386792cd95b65433f262e063751a91b403",
      "unbound": [
        {
          "address": "127.0.0.1",
          "port": 80,
          "reason": "a port below 1024 takes CAP_NET_BIND_SERVICE, which the relay has not"
        },
        {
          "address": "127.0.0.1",
          "port": 8790,
          "reason": "the address is in use"
        }
      ]
    }
    "#);
    assert_eq!(Machine::read(&bytes, &asked)?, Some(machine));

    let bound = Machine::new(digest.clone(), Vec::new())?;
    let bytes = bound.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "machine_digest": "sha256:612bda79f554756a00198eca7c6829386792cd95b65433f262e063751a91b403",
      "unbound": []
    }
    "#);
    assert_eq!(Machine::read(&bytes, &asked)?, Some(bound));

    // 7,187 ports is the most a machine's file of them holds.
    assert_snapshot!(format!("{:?}", published(1..=7188)?.write()), @"Err(Length { length: 1048612, maximum: 1048576 })");
    let fullest = published(1..=7187)?;
    let reason = Reason::new("the address is in use".to_owned())?;
    let answer = Machine::new(
        MachineDigest::of(&fullest.write()?),
        fullest
            .host_ports()
            .iter()
            .map(|port| Unbound {
                address: port.address,
                port: port.port,
                reason: reason.clone(),
            })
            .collect(),
    )?;
    let answer_bytes = answer.write()?;
    assert_eq!(Machine::read(&answer_bytes, &fullest)?, Some(answer));
    assert_snapshot!(
        format!(
            "{} ports: the file {} bytes, its answer {} bytes",
            fullest.host_ports().len(),
            fullest.write()?.len(),
            answer_bytes.len()
        ),
        @"7187 ports: the file 1048466 bytes, its answer 739287 bytes"
    );

    let long = Reason::new("a".repeat(1000))?;
    let too_long = (1..=4300)
        .map(|port| {
            Ok(Unbound {
                address: Ipv4Addr::LOCALHOST,
                port: port.try_into()?,
                reason: long.clone(),
            })
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    assert_snapshot!(format!("{:?}", Machine::new(digest, too_long)?.write()), @"Err(Length { length: 4651626, maximum: 4194304 })");
    Ok(())
}

/// The reader refuses a machine's status that says anything a relay could
/// not have written, and one cut short at any byte. An answer to the
/// machine's file pamird wrote last names no port that file does not
/// publish. An answer to any other file is no answer yet, and gives no port
/// at all.
#[test]
fn machines_statuses_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let asked = published([80, 8790])?;
    let other = MachineDigest::of(&published([80])?.write()?);
    let bytes = Machine::new(
        MachineDigest::of(&asked.write()?),
        vec![
            Unbound {
                address: Ipv4Addr::LOCALHOST,
                port: 80.try_into()?,
                reason: Reason::new("in use".to_owned())?,
            },
            Unbound {
                address: Ipv4Addr::LOCALHOST,
                port: 8790.try_into()?,
                reason: Reason::new("in use".to_owned())?,
            },
        ],
    )?
    .write()?;
    let read = |bytes: &[u8]| Machine::read(bytes, &asked);
    assert_snapshot!(each_field_added_and_removed(&bytes, read)?, @"
    /surprise added: refused
    /machine_digest removed: refused
    /unbound removed: refused
    /version removed: malformed
    /unbound/0/surprise added: refused
    /unbound/0/address removed: refused
    /unbound/0/port removed: refused
    /unbound/0/reason removed: refused
    /unbound/1/surprise added: refused
    /unbound/1/address removed: refused
    /unbound/1/port removed: refused
    /unbound/1/reason removed: refused
    ");

    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "a digest in capitals",
            changed(
                &bytes,
                "/machine_digest",
                json!(format!("sha256:{}", "A".repeat(64))),
            )?,
        ),
        (
            "a digest of another algorithm",
            changed(
                &bytes,
                "/machine_digest",
                json!(format!("sha512:{}", "a".repeat(128))),
            )?,
        ),
        (
            "ports out of order",
            changed(
                &changed(&bytes, "/unbound/0/port", json!(8790))?,
                "/unbound/1/port",
                json!(80),
            )?,
        ),
        (
            "a port twice",
            changed(&bytes, "/unbound/0/port", json!(8790))?,
        ),
        ("port 0", changed(&bytes, "/unbound/0/port", json!(0))?),
        (
            "an address spelled otherwise",
            changed(&bytes, "/unbound/0/address", json!("127.000.0.1"))?,
        ),
        (
            "a port the machine's file does not publish",
            changed(&bytes, "/unbound/0/port", json!(81))?,
        ),
        (
            "that port, in an answer to another file",
            changed(
                &changed(&bytes, "/unbound/0/port", json!(81))?,
                "/machine_digest",
                json!(other.as_str()),
            )?,
        ),
        (
            "that port, in an answer to no file pamird wrote",
            changed(
                &changed(&bytes, "/unbound/0/port", json!(81))?,
                "/machine_digest",
                json!(format!("sha256:{}", "0".repeat(64))),
            )?,
        ),
        (
            "more than a status may be",
            [bytes.as_slice(), &[b' '; Machine::MAXIMUM_LENGTH]].concat(),
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    a digest in capitals: Err(Refused { run_number: None, reason: "`machine_digest` \"sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\": a machine's digest is `sha256:` and 64 lowercase hexadecimal digits" })
    a digest of another algorithm: Err(Refused { run_number: None, reason: "`machine_digest` \"sha512:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\": a machine's digest is `sha256:` and 64 lowercase hexadecimal digits" })
    ports out of order: Err(Refused { run_number: None, reason: "a field is not written as this version writes it" })
    a port twice: Err(Refused { run_number: None, reason: "`unbound` holds `127.0.0.1:8790` twice" })
    port 0: Err(Refused { run_number: None, reason: "invalid value: integer `0`, expected a nonzero u16 at line 6 column 15" })
    an address spelled otherwise: Err(Refused { run_number: None, reason: "invalid IPv4 address syntax at line 5 column 30" })
    a port the machine's file does not publish: Err(Refused { run_number: None, reason: "the status answers for 127.0.0.1:81, and the machine's file does not publish that port" })
    that port, in an answer to another file: Ok(None)
    that port, in an answer to no file pamird wrote: Ok(None)
    more than a status may be: Err(Malformed { reason: "the file is 4194611 bytes, and a file of its kind is at most 4194304" })
    "#);

    cut_at_every_length(&bytes, read)?;
    Ok(())
}
