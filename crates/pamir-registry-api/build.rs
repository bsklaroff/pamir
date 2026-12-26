//! Generates the registry API's Rust code from the schema under `proto/`, and
//! the hash of that schema, by which two builds tell whether they speak the
//! same API.
//!
//! The schema is compiled by protox, a protobuf compiler that is a Rust
//! library, so a build needs no `protoc` on the machine. A client and a server
//! are generated for the service. Neither is given a way to connect by itself,
//! since `pamir-grpc-transport` joins them over a connection it is handed. The
//! generated code takes its doc comments from the schema's comments.

use std::{env, error::Error, fs, path::Path};

use prost::Message;
use sha2::{Digest, Sha256};

const PROTO_ROOT: &str = "proto";

const SCHEMA: &str = "pamir/registry/api.proto";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={PROTO_ROOT}");
    let descriptors = protox::compile([SCHEMA], [PROTO_ROOT])?;
    // The compiled schema holds its comments, so a field whose meaning changes
    // changes the hash with the comment that says it.
    let hash: [u8; 32] = Sha256::digest(descriptors.encode_to_vec()).into();
    fs::write(
        Path::new(&env::var("OUT_DIR")?).join("schema_hash.rs"),
        format!("{hash:?}"),
    )?;
    tonic_prost_build::configure()
        .build_transport(false)
        .compile_fds(descriptors)?;
    Ok(())
}
