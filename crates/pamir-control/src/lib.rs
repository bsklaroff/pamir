//! The control half of pamird: the API, namespaces, and Pamir's config. It is
//! the record of what was asked for, kept in `control.db`.
//!
//! It reaches the worker half only as a client of the node protocol. It
//! does not depend on the worker half's crate, and never opens the worker
//! half's database.
