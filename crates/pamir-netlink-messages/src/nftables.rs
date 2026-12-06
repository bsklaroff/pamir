//! nftables' messages (`NETLINK_NETFILTER`): the events of every change to
//! the ruleset, and the request for its generation. Every committed
//! transaction raises the generation by one, from `u32::MAX` to 1 when it
//! wraps, since the kernel skips 0. The message that ends a transaction
//! carries the new generation and the process that committed it.

use crate::{
    Message, ReadError, Request, attributes,
    kernel::{
        NFNL_SUBSYS_NFTABLES, NFT_MSG_GETGEN, NFT_MSG_NEWGEN, NFTA_GEN_ID, NFTA_GEN_PROC_NAME,
        NFTA_GEN_PROC_PID, NFTA_TABLE_NAME, NLM_F_REQUEST,
    },
};

/// The bytes of nftables' own header (`struct nfgenmsg`).
const HEADER: usize = 4;

/// The type of an nftables message of number `number`.
fn kind(number: u16) -> u16 {
    (NFNL_SUBSYS_NFTABLES << 8) | number
}

/// Asks for the ruleset's generation. The answer is a message like the one
/// that ends a transaction.
pub fn get_generation() -> Request {
    Request::new(kind(NFT_MSG_GETGEN), NLM_F_REQUEST, &[0; HEADER])
}

/// An event of nftables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A change to an object of a table: the table itself, a chain, a rule,
    /// a set, its elements, or another object.
    Object {
        /// The table's family.
        family: u8,
        /// The table's name.
        table: String,
    },
    /// The end of a transaction.
    Generation(Generation),
}

/// The ruleset's generation, and a process. In the message that ends a
/// transaction the process is the one that committed it. In the answer to
/// [`get_generation`] it is the one that asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    /// The ruleset's generation.
    pub id: u32,
    /// The process's number, as the host numbers processes.
    pub process: Option<u32>,
    /// The process's name.
    pub name: Option<String>,
}

/// Reads an event. A message of another subsystem is none.
pub fn read_event(message: &Message<'_>) -> Result<Option<Event>, ReadError> {
    if message.kind >> 8 != NFNL_SUBSYS_NFTABLES {
        return Ok(None);
    }
    if message.kind & 0xff == NFT_MSG_NEWGEN {
        return read_generation(message).map(|generation| Some(Event::Generation(generation)));
    }
    let family = *message
        .body
        .first()
        .ok_or(ReadError::Short("nftables' header"))?;
    for attribute in attributes(message.body.get(HEADER..).unwrap_or(&[])) {
        let attribute = attribute?;
        if attribute.kind == NFTA_TABLE_NAME {
            return Ok(Some(Event::Object {
                family,
                table: attribute.text().into_owned(),
            }));
        }
    }
    Err(ReadError::Short("an object's table"))
}

/// Reads a generation, from the message that ends a transaction or from
/// the answer to [`get_generation`].
pub fn read_generation(message: &Message<'_>) -> Result<Generation, ReadError> {
    let mut id = None;
    let mut process = None;
    let mut name = None;
    for attribute in attributes(message.body.get(HEADER..).unwrap_or(&[])) {
        let attribute = attribute?;
        match attribute.kind {
            NFTA_GEN_ID => id = Some(attribute.u32_big_endian()?),
            NFTA_GEN_PROC_PID => process = Some(attribute.u32_big_endian()?),
            NFTA_GEN_PROC_NAME => name = Some(attribute.text().into_owned()),
            _ => {}
        }
    }
    Ok(Generation {
        id: id.ok_or(ReadError::Short("a generation"))?,
        process,
        name,
    })
}
