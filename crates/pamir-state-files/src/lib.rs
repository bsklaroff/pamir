//! The formats of the state files Pamir's services leave for each other under
//! `/run/pamir`: what pamird writes for the relay and for the registry, the
//! statuses the relay writes back, and where each run of a pod keeps its
//! sockets, FIFOs, and output.
//!
//! Each file is one JSON object, read strictly: a reader refuses a field it
//! does not know, one given twice, and one that is missing. Each carries the
//! version of its format, and a reader reads its own version and no other.
//! This crate turns values into bytes and bytes into values, and makes no
//! system call: the programs that use it write each file atomically, and read
//! and watch the directories themselves. See
//! `docs/reference/internals/state-files.md`.
//!
//! netshim reads none of these files, and does not depend on this crate.

mod error;
mod file_name;
mod json;
mod label;
pub mod paths;
pub mod registry;
pub mod relay;
mod set;
pub mod status;

pub use error::{ReadError, ShapeError, WriteError};
pub use file_name::{FileNameError, Run, RunNumber, RunNumberError};
pub use label::{Caller, Label, Labels, Manager, Who};

/// The version of the relay's files and exchanges. A pod's file, a
/// namespace's file, the machine's file, the relay's statuses, and the
/// resolver's exchange, which hands the relay its two sockets, all carry it.
/// A change to any of them is a new version, and restarts both pamird and
/// the relay.
pub const RELAY_VERSION: u32 = 1;

/// The relay's user, and its group of the same name. Install makes them,
/// and pamird gives the relay's directories to them.
pub const RELAY_USER: &str = "pamir-relay";

/// The version of the registry's files: a namespace's file and the machine's
/// file. A change to either is a new version, and restarts both pamird and
/// the registry.
pub const REGISTRY_VERSION: u32 = 1;
