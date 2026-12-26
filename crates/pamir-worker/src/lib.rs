//! The worker role of pamird: pods, their output, pamird's end of the relay
//! API, the services' runtime directories, and the netwall. It is the record of
//! what is on this node, kept in its store, `/var/lib/pamir/worker`.
//!
//! It serves the worker API to the control role. It does not depend on
//! the control role's crate, and never opens the control role's database.

pub mod directories;
pub mod nft;
pub mod output;
mod relay;
pub mod resolver;
pub mod role;
