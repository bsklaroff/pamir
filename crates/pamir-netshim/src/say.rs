//! The lines netshim prints. Its standard error may be a FIFO that the relay
//! reads, and a write to a full FIFO waits. So netshim prints little enough
//! never to fill one. It prints a line at its start, a line for why it ends,
//! and the first of each kind of fault. It prints nothing for each connection
//! or lookup. A line is plain text with no time and no level, since the relay
//! stamps each line with the time it read it.

use std::{
    cell::Cell,
    fmt,
    io::{self, Write},
};

/// Writes one line to standard error. A line that cannot be written is
/// dropped.
pub fn say(line: fmt::Arguments<'_>) {
    let mut text = line.to_string();
    text.push('\n');
    let _dropped = io::stderr().lock().write_all(text.as_bytes());
}

/// A kind of fault. netshim prints the first fault of each kind.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Fault {
    /// A new name refused at the names' limit.
    NameAtLimit,
    /// A new name refused because the names file could not take it.
    NameNotRecorded,
    /// A connection's frame that does not read.
    Frame,
    /// A control message whose fields do not read.
    Message,
    /// A control message whose header does not read.
    ControlHeader,
    /// A file that could not be bound.
    File,
    /// An upstream's file whose socket failed for good.
    Upstream,
    /// A move of `ingress.sock` into place that failed.
    Move,
}

impl Fault {
    fn bit(self) -> u8 {
        match self {
            Self::NameAtLimit => 1,
            Self::NameNotRecorded => 1 << 1,
            Self::Frame => 1 << 2,
            Self::Message => 1 << 3,
            Self::ControlHeader => 1 << 4,
            Self::File => 1 << 5,
            Self::Move => 1 << 6,
            Self::Upstream => 1 << 7,
        }
    }
}

/// The kinds of fault already printed.
#[derive(Debug, Default)]
pub(crate) struct Faults(Cell<u8>);

impl Faults {
    /// Prints `line` where it is the first fault of its kind.
    pub(crate) fn first(&self, fault: Fault, line: fmt::Arguments<'_>) {
        let printed = self.0.get();
        if printed & fault.bit() == 0 {
            self.0.set(printed | fault.bit());
            say(line);
        }
    }
}
