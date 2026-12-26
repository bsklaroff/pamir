//! Generates the worker API's Rust code from the schema under `proto/`, and
//! the hash of that schema, by which two builds tell whether they speak the
//! same API.
//!
//! The schema is compiled by protox, a protobuf compiler that is a Rust
//! library, so a build needs no `protoc` on the machine. It imports the
//! shared package of the records' schema, from `pamir-records`, for every
//! message a role also stores. That package is not generated again: the
//! generated code names `pamir-records`' module for it, so a record and the
//! message that carries it are one Rust type.
//!
//! A client and a server are generated for the service. Neither is given a
//! way to connect by itself, since the crate joins them over a connection it
//! is handed. The generated code takes its doc comments from the schema's
//! comments.

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use prost::Message;
use sha2::{Digest, Sha256};

const PROTO_ROOT: &str = "proto";

/// The records' schema. The worker API's schema imports it.
const RECORDS_ROOT: &str = "../pamir-records/proto";

/// The records package that the worker API imports, and the module of
/// `pamir-records` it is generated in.
const SHARED_PACKAGE: (&str, &str) = (".pamir.records.shared", "::pamir_records::shared::schema");

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={PROTO_ROOT}");
    println!("cargo::rerun-if-changed={RECORDS_ROOT}");
    let mut files = Vec::new();
    find_schema_files(Path::new(PROTO_ROOT), &mut files)?;
    files.sort();
    let descriptors = protox::compile(&files, [PROTO_ROOT, RECORDS_ROOT])?;
    // The compiled schema holds what it imports, and its comments, so a field
    // whose meaning changes changes the hash with the comment that says it.
    let hash: [u8; 32] = Sha256::digest(descriptors.encode_to_vec()).into();
    fs::write(
        Path::new(&env::var("OUT_DIR")?).join("schema_hash.rs"),
        format!("{hash:?}"),
    )?;
    let (package, module) = SHARED_PACKAGE;
    tonic_prost_build::configure()
        .build_transport(false)
        .extern_path(package, module)
        .compile_fds(descriptors)?;
    Ok(())
}

/// Collects the `.proto` files under `directory`, as paths from the schema's
/// root.
fn find_schema_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            find_schema_files(&path, files)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "proto")
        {
            files.push(path.strip_prefix(PROTO_ROOT)?.to_path_buf());
        }
    }
    Ok(())
}
