//! The rules pamird and the registry share for containerd's image store.
//! pamird serves the image API and the registry the registry's protocol,
//! and both write image records to one store.
//!
//! How a repository and a tag name a record, which containerd namespace is
//! a namespace's, the labels containerd's collector follows and the check
//! of the reserve live here, so that a record either writes is one the
//! other reads the same way.
