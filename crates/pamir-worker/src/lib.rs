//! The worker half of pamird: pods, the state files the relay and the registry
//! read, and the netwall. It is the record of what is on this node, kept in
//! `worker.db`.
//!
//! It serves the node protocol to the control half. It does not depend on
//! the control half's crate, and never opens the control half's database.

pub mod directories;
pub mod nft;
pub mod resolver;
