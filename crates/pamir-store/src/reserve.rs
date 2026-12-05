//! The reserve of free space the store keeps, and the check a push, a pull,
//! and an unpack make against it before they begin.
//!
//! containerd may keep its content and its snapshots on two filesystems, so
//! an operation is checked against each filesystem that takes its writes.
//! See `docs/reference/internals/image-store.md`.

use std::{io, os::fd::AsFd};

use rustix::fs::fstatvfs;

/// The bytes that must stay free on each filesystem the store is on. Nothing
/// that writes to the filesystem begins while less is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reserve(u64);

impl Reserve {
    /// The reserve Pamir keeps unless its config names another: 5 GB.
    pub const DEFAULT: Self = Self(5_000_000_000);

    pub fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    pub fn bytes(&self) -> u64 {
        self.0
    }
}

/// The part of the store that takes an operation's writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writes {
    /// A push writes compressed blobs to containerd's content.
    Content,
    /// An unpack writes an image's files to containerd's snapshots.
    Snapshots,
    /// A pull from an outside registry writes to both.
    Both,
}

/// The bytes free on the filesystem of each of the store's two directories,
/// each as [`free_bytes`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Free {
    pub content: u64,
    pub snapshots: u64,
}

/// Returns `true` if an operation may begin. An operation may not begin
/// while a filesystem that takes its writes has less than the reserve free.
pub fn may_begin(writes: Writes, free: Free, reserve: Reserve) -> bool {
    let content = free.content >= reserve.0;
    let snapshots = free.snapshots >= reserve.0;
    match writes {
        Writes::Content => content,
        Writes::Snapshots => snapshots,
        Writes::Both => content && snapshots,
    }
}

/// Reads the bytes free on the filesystem that holds an open directory.
///
/// The count is the one an unprivileged writer may use, as `df` shows it.
/// containerd runs as root and may write a little more, so the check
/// refuses a little early and never late.
pub fn free_bytes(directory: impl AsFd) -> io::Result<u64> {
    let filesystem = fstatvfs(directory)?;
    Ok(filesystem.f_bavail.saturating_mul(filesystem.f_frsize))
}
