//! Lookups: the questions a pod's programs send to the resolver their
//! `resolv.conf` names, and netshim's answers. The pod's rules send each
//! question to netshim. An answer has the question's id and, where the question
//! reads, the question as it came, and at most one record, so it is never cut
//! short and no answer needs TCP. A program that asks over TCP all the same is
//! answered the same way.
//!
//! | The question | The answer |
//! |---|---|
//! | for an IPv4 address, a name netshim holds, or a new name with room left | its address |
//! | for an IPv4 address, a new name at the limit | a server failure |
//! | any other type, for a name that reads as a [`Hostname`] | no records |
//! | a name that does not read as a [`Hostname`] | no such name |
//! | not a standard query, not one question, or not the internet class | refused |
//! | a question that does not read | a format error |
//! | too short to hold a header, or itself an answer | none |

use std::{io, net::Ipv4Addr};

use pamir_identifiers::Hostname;
use pamir_wire_protocol::socket::{Stream, read_exactly, write_all};
use tokio::net::UdpSocket;

use crate::Shared;

/// The most bytes netshim reads of a question. A question holds a name of at
/// most 255 bytes, and a resolver adds a few records of its options.
pub const MAXIMUM_QUESTION: usize = 512;

/// How long a program may keep an answer, in seconds. A name keeps its
/// address for the pod's life, so the answer stays true.
const TIME_TO_LIVE: u32 = 60 * 60;

const HEADER: usize = 12;
const RESPONSE: u16 = 0x8000;
const OPCODE: u16 = 0x7800;
const RECURSION_DESIRED: u16 = 0x0100;
const RECURSION_AVAILABLE: u16 = 0x0080;
const TYPE_ADDRESS: u16 = 1;
const CLASS_INTERNET: u16 = 1;
const FORMAT_ERROR: u16 = 1;
const SERVER_FAILURE: u16 = 2;
const NO_SUCH_NAME: u16 = 3;
const REFUSED: u16 = 5;

/// The answer to `message`, or `None` where it is answered with nothing.
/// `address` gives the address of a name asked for one, or `None` where the
/// name is refused.
pub fn answer(
    message: &[u8],
    address: impl FnOnce(&Hostname) -> Option<Ipv4Addr>,
) -> Option<Vec<u8>> {
    let header: &[u8; HEADER] = message.first_chunk()?;
    let flags = u16::from_be_bytes([header[2], header[3]]);
    if flags & RESPONSE != 0 {
        return None;
    }
    let respond = |code: u16, question: &[u8], record: Option<Ipv4Addr>| {
        let mut out = Vec::with_capacity(HEADER + question.len() + 16);
        out.extend_from_slice(&header[..2]);
        let flags = RESPONSE | (flags & (OPCODE | RECURSION_DESIRED)) | RECURSION_AVAILABLE | code;
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&u16::from(!question.is_empty()).to_be_bytes());
        out.extend_from_slice(&u16::from(record.is_some()).to_be_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(question);
        if let Some(record) = record {
            // The record's name points at the question's name, at byte 12 of
            // the message.
            out.extend_from_slice(&[0xc0, 0x0c]);
            out.extend_from_slice(&TYPE_ADDRESS.to_be_bytes());
            out.extend_from_slice(&CLASS_INTERNET.to_be_bytes());
            out.extend_from_slice(&TIME_TO_LIVE.to_be_bytes());
            out.extend_from_slice(&4_u16.to_be_bytes());
            out.extend_from_slice(&record.octets());
        }
        out
    };
    let questions = u16::from_be_bytes([header[4], header[5]]);
    if flags & OPCODE != 0 || questions != 1 {
        return Some(respond(REFUSED, &[], None));
    }
    let Some((name, end)) = read_name(message) else {
        return Some(respond(FORMAT_ERROR, &[], None));
    };
    let Some([type_high, type_low, class_high, class_low]) = message
        .get(end..)
        .and_then(|rest| rest.first_chunk::<4>())
        .copied()
    else {
        return Some(respond(FORMAT_ERROR, &[], None));
    };
    let question = message.get(HEADER..end + 4).unwrap_or_default();
    if u16::from_be_bytes([class_high, class_low]) != CLASS_INTERNET {
        return Some(respond(REFUSED, question, None));
    }
    let Some(name) = name else {
        return Some(respond(NO_SUCH_NAME, question, None));
    };
    if u16::from_be_bytes([type_high, type_low]) != TYPE_ADDRESS {
        return Some(respond(0, question, None));
    }
    Some(match address(&name) {
        Some(given) => respond(0, question, Some(given)),
        None => respond(SERVER_FAILURE, question, None),
    })
}

/// The response code of `answer`.
fn code(answer: &[u8]) -> u16 {
    answer.get(3).map_or(0, |flags| u16::from(flags & 0x0f))
}

/// Reads the question's name, from the end of the header. Returns the
/// name, with its letters lowered, if it reads as a [`Hostname`], and where
/// the name ends. A name in a question is never compressed.
fn read_name(message: &[u8]) -> Option<(Option<Hostname>, usize)> {
    let mut at = HEADER;
    let mut text = Vec::new();
    let mut hostname = true;
    loop {
        let length = usize::from(*message.get(at)?);
        at += 1;
        if length == 0 {
            break;
        }
        if length > 63 || at + length - HEADER >= 255 {
            return None;
        }
        let label = message.get(at..at + length)?;
        at += length;
        // A label that holds a dot would read as two.
        hostname &= !label.contains(&b'.');
        if !text.is_empty() {
            text.push(b'.');
        }
        text.extend(label.iter().map(u8::to_ascii_lowercase));
    }
    let name = if hostname {
        Hostname::try_from(text.as_slice()).ok()
    } else {
        None
    };
    Some((name, at))
}

/// Answers the lookups that arrive on `socket`, one datagram to one answer.
/// An answer the socket will not take now is dropped, as the network would.
/// Returns once the socket has failed for good.
pub(crate) async fn serve(shared: &Shared, socket: UdpSocket) -> io::Error {
    let mut buffer = [0; MAXIMUM_QUESTION];
    loop {
        let (length, from) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            Err(error) => return error,
        };
        let message = buffer.get(..length).unwrap_or_default();
        if let Some(answer) = answer(message, |name| shared.address(name)) {
            let _dropped = socket.try_send_to(&answer, from);
        }
    }
}

/// Answers the lookups a program sends over a TCP connection, each behind
/// two bytes of its length, until the program closes it. A length longer
/// than [`MAXIMUM_QUESTION`] closes the connection, and so does a message that
/// is no question, after its format error where it gets one. A program that
/// speaks something else to port 53 then holds nothing. `address` is as for
/// [`answer`].
pub async fn serve_stream(
    stream: &impl Stream,
    mut address: impl FnMut(&Hostname) -> Option<Ipv4Addr>,
) {
    let mut buffer = [0; MAXIMUM_QUESTION];
    loop {
        let mut length = [0; 2];
        if read_exactly(stream, &mut length).await.is_err() {
            return;
        }
        let Some(message) = buffer.get_mut(..usize::from(u16::from_be_bytes(length))) else {
            return;
        };
        if read_exactly(stream, message).await.is_err() {
            return;
        }
        let Some(answer) = answer(message, &mut address) else {
            return;
        };
        let mut out = Vec::with_capacity(2 + answer.len());
        out.extend_from_slice(&u16::try_from(answer.len()).unwrap_or(0).to_be_bytes());
        out.extend_from_slice(&answer);
        if write_all(stream, &out).await.is_err() || code(&answer) == FORMAT_ERROR {
            return;
        }
    }
}
