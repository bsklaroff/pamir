//! The worker role of pamird: pods, the state files the relay and the registry
//! read, and the netwall. It is the record of what is on this node, kept in its
//! store, `/var/lib/pamir/worker`.
//!
//! It serves the node protocol to the control role. It does not depend on
//! the control role's crate, and never opens the control role's database.

pub mod directories;
pub mod nft;
pub mod resolver;
