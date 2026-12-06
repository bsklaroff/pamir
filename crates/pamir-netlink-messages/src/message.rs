//! The framing every netlink family shares: a 16-byte header, the family's
//! own header, and attributes, each a length, a type, and a value padded to
//! four bytes. A reader checks every length against the bytes it holds.

use std::{
    borrow::Cow,
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::kernel::{NLA_F_NESTED, NLA_TYPE_MASK, NLMSG_DONE, NLMSG_ERROR};

/// The bytes of a message's header.
const HEADER: usize = 16;

/// The bytes of an attribute's length and type.
const ATTRIBUTE_HEADER: usize = 4;

/// `length` rounded up to a multiple of four, as netlink aligns everything.
pub(crate) fn aligned(length: usize) -> usize {
    (length + 3) & !3
}

/// A message to the kernel, built up a part at a time. The socket gives it
/// its sequence number when it sends it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    bytes: Vec<u8>,
    nests: Vec<usize>,
    fault: Option<BuildError>,
}

impl Request {
    /// A message of `kind` with `flags`, whose family's own header is
    /// `header`.
    pub fn new(kind: u16, flags: u16, header: &[u8]) -> Request {
        let mut bytes = vec![0; HEADER];
        bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
        bytes[6..8].copy_from_slice(&flags.to_ne_bytes());
        bytes.extend_from_slice(header);
        bytes.resize(aligned(bytes.len()), 0);
        Request {
            bytes,
            nests: Vec::new(),
            fault: None,
        }
    }

    /// Adds an attribute of `kind` holding `value`. [`Request::bytes`]
    /// refuses a message with a value past the 65,531 bytes that an
    /// attribute's length can say.
    pub fn attribute(&mut self, kind: u16, value: &[u8]) -> &mut Request {
        let length = self.length(ATTRIBUTE_HEADER + value.len());
        self.bytes.extend_from_slice(&length.to_ne_bytes());
        self.bytes.extend_from_slice(&kind.to_ne_bytes());
        self.bytes.extend_from_slice(value);
        self.bytes.resize(aligned(self.bytes.len()), 0);
        self
    }

    /// Adds an attribute holding a number in the host's byte order.
    pub fn attribute_u32(&mut self, kind: u16, value: u32) -> &mut Request {
        self.attribute(kind, &value.to_ne_bytes())
    }

    /// Adds an attribute holding text, ended by a zero byte as the kernel
    /// reads a name.
    pub fn attribute_text(&mut self, kind: u16, text: &str) -> &mut Request {
        let mut value = text.as_bytes().to_vec();
        value.push(0);
        self.attribute(kind, &value)
    }

    /// Opens an attribute of `kind` that holds the attributes added until
    /// [`Request::end_nested`]. [`Request::bytes`] refuses a message with an
    /// attribute left open.
    pub fn begin_nested(&mut self, kind: u16) -> &mut Request {
        self.nests.push(self.bytes.len());
        self.bytes.extend_from_slice(&[0, 0]);
        self.bytes
            .extend_from_slice(&(kind | NLA_F_NESTED).to_ne_bytes());
        self
    }

    /// Closes the attribute opened last, and writes its length into it. A
    /// close with none open makes the message refused.
    pub fn end_nested(&mut self) -> &mut Request {
        match self.nests.pop() {
            Some(start) => {
                let length = self.length(self.bytes.len() - start);
                self.bytes[start..start + 2].copy_from_slice(&length.to_ne_bytes());
            }
            None => {
                self.fault.get_or_insert(BuildError::Unopened);
            }
        }
        self
    }

    /// Adds bytes as they are, for a structure among the attributes, such as
    /// a veth's peer and a record's tuple.
    pub fn raw(&mut self, bytes: &[u8]) -> &mut Request {
        self.bytes.extend_from_slice(bytes);
        self.bytes.resize(aligned(self.bytes.len()), 0);
        self
    }

    /// The message's bytes, with its length and `sequence` written in. A
    /// message with an attribute too long for its length, or with its
    /// nested attributes not each closed once, is refused.
    pub fn bytes(&self, sequence: u32) -> Result<Vec<u8>, BuildError> {
        if let Some(fault) = self.fault {
            return Err(fault);
        }
        if !self.nests.is_empty() {
            return Err(BuildError::Unclosed);
        }
        let mut bytes = self.bytes.clone();
        let length = u32::try_from(bytes.len()).map_err(|_| BuildError::TooLong)?;
        bytes[0..4].copy_from_slice(&length.to_ne_bytes());
        bytes[8..12].copy_from_slice(&sequence.to_ne_bytes());
        Ok(bytes)
    }

    /// An attribute's length, noting one too long to say.
    fn length(&mut self, length: usize) -> u16 {
        u16::try_from(length).unwrap_or_else(|_| {
            self.fault.get_or_insert(BuildError::TooLong);
            0
        })
    }
}

/// A message that could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// An attribute is longer than its length can say.
    TooLong,
    /// A nested attribute was left open.
    Unclosed,
    /// A nested attribute was closed with none open.
    Unopened,
}

impl Display for BuildError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            BuildError::TooLong => "an attribute is longer than netlink can carry",
            BuildError::Unclosed => "a nested attribute was left open",
            BuildError::Unopened => "a nested attribute was closed with none open",
        })
    }
}

impl Error for BuildError {}

/// A message read from the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'a> {
    /// The message's type.
    pub kind: u16,
    /// Its flags.
    pub flags: u16,
    /// The sequence number of the request it answers. An event carries the
    /// number of the request that caused it, or zero.
    pub sequence: u32,
    /// The body after the header: the family's own header and the
    /// attributes.
    pub body: &'a [u8],
}

impl Message<'_> {
    /// The message's answer to its request, if it ends one: an
    /// acknowledgement, an error, or the end of a dump. A dump that the
    /// kernel cut short ends with its error in the message that ends it, so
    /// that end reads as the error. A dump that a change interrupted ends as
    /// a whole one does, with `NLM_F_DUMP_INTR` in its messages' flags, and
    /// the caller checks the flag.
    pub fn answer(&self) -> Result<Option<Answer>, ReadError> {
        match self.kind {
            NLMSG_DONE => match self.error() {
                Some(errno) => Ok(Some(Answer::Error { errno })),
                None => Ok(Some(Answer::Done)),
            },
            NLMSG_ERROR => match self.error() {
                Some(errno) => Ok(Some(Answer::Error { errno })),
                None if self.body.len() >= 4 => Ok(Some(Answer::Ack)),
                None => Err(ReadError::Short("an error")),
            },
            _ => Ok(None),
        }
    }

    /// The error in the first four bytes of the body, where it is not zero.
    /// The end of a dump may carry no body.
    fn error(&self) -> Option<u32> {
        let bytes = self.body.get(0..4)?;
        let error = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        (error != 0).then_some(error.unsigned_abs())
    }
}

/// A message's answer to the request it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The request was done.
    Ack,
    /// The request was refused, or the dump cut short.
    Error {
        /// The error's number, as `errno` holds it.
        errno: u32,
    },
    /// A dump ended.
    Done,
}

/// Reads the messages of one datagram, in order.
pub fn messages(bytes: &[u8]) -> Messages<'_> {
    Messages { rest: bytes }
}

/// The messages of one datagram.
#[derive(Clone, Debug)]
pub struct Messages<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Messages<'a> {
    type Item = Result<Message<'a>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let Some(header) = self.rest.get(0..HEADER) else {
            self.rest = &[];
            return Some(Err(ReadError::Short("a message's header")));
        };
        let length = usize::try_from(u32::from_ne_bytes([
            header[0], header[1], header[2], header[3],
        ]))
        .unwrap_or(usize::MAX);
        if length < HEADER || length > self.rest.len() {
            self.rest = &[];
            return Some(Err(ReadError::Length("a message")));
        }
        let message = Message {
            kind: u16::from_ne_bytes([header[4], header[5]]),
            flags: u16::from_ne_bytes([header[6], header[7]]),
            sequence: u32::from_ne_bytes([header[8], header[9], header[10], header[11]]),
            body: &self.rest[HEADER..length],
        };
        self.rest = self.rest.get(aligned(length)..).unwrap_or(&[]);
        Some(Ok(message))
    }
}

/// An attribute read from a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attribute<'a> {
    /// The attribute's type, without its flags.
    pub kind: u16,
    /// Its value.
    pub value: &'a [u8],
}

impl<'a> Attribute<'a> {
    /// The value as a number in the host's byte order.
    pub fn u32(&self) -> Result<u32, ReadError> {
        let bytes: [u8; 4] = self
            .value
            .try_into()
            .map_err(|_| ReadError::Size("a number"))?;
        Ok(u32::from_ne_bytes(bytes))
    }

    /// The value as a number in network byte order.
    pub fn u32_big_endian(&self) -> Result<u32, ReadError> {
        let bytes: [u8; 4] = self
            .value
            .try_into()
            .map_err(|_| ReadError::Size("a number"))?;
        Ok(u32::from_be_bytes(bytes))
    }

    /// The value as text that ends at its first zero byte. Bytes that are
    /// not UTF-8 read as the replacement character: Linux takes a device's
    /// name in bytes that are not UTF-8, and cuts a process's name to 15
    /// bytes, inside a character or not. Pamir's own names are ASCII, so
    /// such a name equals none of them, and a match on a name stays exact.
    pub fn text(&self) -> Cow<'a, str> {
        let bytes = self.value.split(|byte| *byte == 0).next().unwrap_or(&[]);
        String::from_utf8_lossy(bytes)
    }
}

/// Reads the attributes in `bytes`, in order.
pub fn attributes(bytes: &[u8]) -> Attributes<'_> {
    Attributes { rest: bytes }
}

/// The attributes of a message, or of a nested attribute.
#[derive(Clone, Debug)]
pub struct Attributes<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Attributes<'a> {
    type Item = Result<Attribute<'a>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let Some(header) = self.rest.get(0..ATTRIBUTE_HEADER) else {
            self.rest = &[];
            return Some(Err(ReadError::Short("an attribute's header")));
        };
        let length = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        if length < ATTRIBUTE_HEADER || length > self.rest.len() {
            self.rest = &[];
            return Some(Err(ReadError::Length("an attribute")));
        }
        let attribute = Attribute {
            kind: u16::from_ne_bytes([header[2], header[3]]) & NLA_TYPE_MASK,
            value: &self.rest[ATTRIBUTE_HEADER..length],
        };
        self.rest = self.rest.get(aligned(length)..).unwrap_or(&[]);
        Some(Ok(attribute))
    }
}

/// Bytes that do not read as a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The bytes end before the part named.
    Short(&'static str),
    /// The part named gives a length the bytes do not hold.
    Length(&'static str),
    /// The part named, a value of a fixed size, has another size.
    Size(&'static str),
}

impl Display for ReadError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Short(part) => write!(formatter, "the message ends before {part}"),
            ReadError::Length(part) => {
                write!(formatter, "{part} gives a length the message does not hold")
            }
            ReadError::Size(part) => write!(formatter, "{part} has the wrong size"),
        }
    }
}

impl Error for ReadError {}
