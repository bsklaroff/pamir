//! Generates containerd's API as Rust code from the schema under `proto/`.
//!
//! The schema comes from containerd, copied at one release. `proto/README.md`
//! names that release. protox compiles the schema, as it compiles Pamir's
//! schema in `pamir-api`, so a build needs no `protoc` on the machine.
//!
//! Every `.proto` file is compiled, so the copy is checked whole. A client
//! and a server are generated for each service: Pamir's programs use the
//! clients, and the fake containerd of the tests implements the servers. No
//! client is given a way to connect by itself, since every call goes through
//! the one connection `client` makes.
//!
//! The generated code carries none of the schema's comments. They are
//! written for Go's documentation, and rustdoc reads parts of them as broken
//! links and as examples to run.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

const PROTO_ROOT: &str = "proto";

/// The package whose messages carry a blob's bytes. Their `data` fields are
/// generated as `Bytes`, so a reader hands the bytes on without a copy.
const CONTENT_PACKAGE: &str = ".containerd.services.content.v1";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={PROTO_ROOT}");
    let mut files = Vec::new();
    find_schema_files(Path::new(PROTO_ROOT), &mut files)?;
    files.sort();
    let mut descriptors = protox::compile(&files, [PROTO_ROOT])?;
    for file in &mut descriptors.file {
        file.source_code_info = None;
    }
    tonic_prost_build::configure()
        .build_transport(false)
        .bytes(CONTENT_PACKAGE)
        .include_file("containerd.rs")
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
