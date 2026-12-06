//! Netlink messages, built and read as bytes: the framing every family shares,
//! the route family's messages that the netwall and a pod's start send,
//! nftables' events, and the listing, reading, and deletion of connection
//! records. It makes no system call, and each program that uses it keeps its
//! own socket. `docs/reference/internals/netwall.md` describes how Pamir speaks
//! netlink.
//!
//! The kernel's numbers are written out in [`kernel`], each as the kernel
//! names it.

pub mod conntrack;
pub mod kernel;
mod message;
pub mod nftables;
pub mod route;

pub use message::{
    Answer, Attribute, Attributes, BuildError, Message, Messages, ReadError, Request, attributes,
    messages,
};
