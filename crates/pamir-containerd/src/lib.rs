//! containerd's gRPC API, and the client for Pamir's programs.
//!
//! [`api`] is containerd's own schema as Rust code, with a client and a
//! server for each service. The rest is the little that sits over it:
//!
//! - [`client`] makes the connection, and hands out the generated clients
//!   with each call's namespace, lease, and deadline already set.
//! - [`failure`] says which of three kinds of failure a failed call was.
//! - [`content`] reads a blob to a bound and writes one.
//! - [`follow`] follows containerd's events across its restarts.
//! - [`namespaces`] finds whether containerd has a namespace.
//! - [`store`] asks containerd where its store is, and judges its version.
//! - [`transfer`] makes the request for a pull.
//!
//! See `docs/reference/internals/containerd.md`.

pub mod client;
pub mod content;
pub mod failure;
pub mod follow;
pub mod namespaces;
pub mod store;
pub mod transfer;

/// containerd's API, generated from its schema.
#[expect(
    clippy::allow_attributes_without_reason,
    reason = "tonic's generated code allows lints without one"
)]
pub mod api {
    include!(concat!(env!("OUT_DIR"), "/containerd.rs"));
}
