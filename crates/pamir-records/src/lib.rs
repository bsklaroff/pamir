//! pamird's records, and the pure core of both its roles: the schema of each
//! role's records, the list of migrations each role's store follows, and each
//! role's state, `decide`, and `apply`. Nothing here reads a file or
//! calls anyone, so every rule about records is tested with no store.
//! `pamir-database` stores each role's records, and the roles' crates
//! act on the decisions. See `docs/reference/internals/records.md`.

pub mod control;
pub mod worker;
