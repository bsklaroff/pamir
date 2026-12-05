//! The rules pamird and the registry share for containerd's image store.
//! Both programs write image records to one store.
//!
//! The crate holds the name of an image record, the containerd namespace of
//! a Pamir namespace, the reader of a manifest, the labels containerd's
//! garbage collector follows, the leases Pamir keeps, and the check of the
//! reserve.
//! A record that one program writes therefore reads the same way to the
//! other.
//!
//! Everything here is a type or a plain function, and nothing calls
//! containerd. The one system call is the reading of free space in
//! [`reserve`]. See `docs/reference/internals/image-store.md`.
//!
//! Some rules have no caller but their tests while pamird and the registry
//! are stubs. They are kept on purpose, as the rules the two are written
//! against.

pub mod lease;
pub mod manifest;
pub mod namespace;
pub mod record;
pub mod reserve;
