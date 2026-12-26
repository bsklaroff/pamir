//! The control role of pamird: the API, namespaces, Pamir's config, and what
//! the registry is told. It is the record of what was asked for, kept in its
//! store, `/var/lib/pamir/control`.
//!
//! It reaches the worker role only as a client of the worker API. It
//! does not depend on the worker role's crate, and never opens the worker
//! role's database.

pub mod directories;
mod registry;
pub mod role;
