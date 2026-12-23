//! The control role of pamird: the API, namespaces, and Pamir's config. It is
//! the record of what was asked for, kept in its store,
//! `/var/lib/pamir/control`.
//!
//! It reaches the worker role only as a client of the node protocol. It
//! does not depend on the worker role's crate, and never opens the worker
//! role's database.
