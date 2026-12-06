use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_netlink_messages::{
    Request,
    kernel::{NFNL_SUBSYS_CTNETLINK, NFNL_SUBSYS_NFTABLES},
    messages,
    nftables::{get_generation, read_event, read_generation},
};

use crate::{hex, recorded};

/// The request for the generation as bytes, and the kernel's answer to it.
/// Then the events the kernel sent for three transactions: a table with a
/// set loaded, another table with a chain loaded, and the whole ruleset
/// flushed. Each object's message names its table and family, and the
/// message that ends each transaction carries the generation and the
/// process that committed it. A message of another subsystem is none, and
/// an object's message that names no table is refused.
#[test]
fn reads_the_kernels_events_and_generation() -> Result<(), Box<dyn Error>> {
    let mut read = String::new();
    writeln!(
        read,
        "get_generation:\n{}",
        hex(&get_generation().bytes(1)?)
    )?;
    for bytes in recorded(include_str!("recorded/generation.hex"))? {
        for message in messages(&bytes) {
            writeln!(read, "answer: {:?}", read_generation(&message?)?)?;
        }
    }
    for bytes in recorded(include_str!("recorded/nftables-events.hex"))? {
        for message in messages(&bytes) {
            let message = message?;
            writeln!(
                read,
                "type {:#06x}: {:?}",
                message.kind,
                read_event(&message)?
            )?;
        }
    }
    let other = Request::new(NFNL_SUBSYS_CTNETLINK << 8, 0, &[1, 0, 0, 0]).bytes(1)?;
    writeln!(
        read,
        "another subsystem: {:?}",
        read_event(&messages(&other).next().ok_or("no message")??)
    )?;
    let nameless = Request::new(NFNL_SUBSYS_NFTABLES << 8, 0, &[1, 0, 0, 0]).bytes(1)?;
    writeln!(
        read,
        "an object with no table's name: {:?}",
        read_event(&messages(&nameless).next().ok_or("no message")??)
    )?;
    assert_snapshot!(read, @r#"
    get_generation:
    14 00 00 00 10 0a 01 00 01 00 00 00 00 00 00 00
    00 00 00 00

    answer: Generation { id: 1, process: Some(327835), name: Some("python3") }
    type 0x0a00: Some(Object { family: 1, table: "pamir-host-a" })
    type 0x0a09: Some(Object { family: 1, table: "pamir-host-a" })
    type 0x0a0f: Some(Generation(Generation { id: 2, process: Some(327840), name: Some("nft") }))
    type 0x0a00: Some(Object { family: 2, table: "other" })
    type 0x0a03: Some(Object { family: 2, table: "other" })
    type 0x0a0f: Some(Generation(Generation { id: 3, process: Some(327841), name: Some("nft") }))
    type 0x0a0b: Some(Object { family: 1, table: "pamir-host-a" })
    type 0x0a02: Some(Object { family: 1, table: "pamir-host-a" })
    type 0x0a05: Some(Object { family: 2, table: "other" })
    type 0x0a02: Some(Object { family: 2, table: "other" })
    type 0x0a0f: Some(Generation(Generation { id: 4, process: Some(327842), name: Some("nft") }))
    another subsystem: Ok(None)
    an object with no table's name: Err(Short("an object's table"))
    "#);
    Ok(())
}
