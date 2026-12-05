//! Generates the API's Rust code from the schema under `proto/`.
//!
//! The schema is compiled by protox, a protobuf compiler that is a Rust
//! library, so a build needs no `protoc` on the machine.
//!
//! Every `.proto` file under `proto/` is compiled, which is also what the
//! API's reference is written from (`pamir-dev`), so the code and the
//! reference hold the same schema.
//!
//! The generated code takes its doc comments from the schema's comments. The
//! descriptors embedded for reflection go without them, since a program
//! that serves them keeps them in memory.

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use prost::Message;

const PROTO_ROOT: &str = "../../proto";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={PROTO_ROOT}");
    let mut files = Vec::new();
    find_schema_files(Path::new(PROTO_ROOT), &mut files)?;
    files.sort();
    let mut descriptors = protox::compile(&files, [PROTO_ROOT])?;
    tonic_prost_build::configure().compile_fds(descriptors.clone())?;
    for file in &mut descriptors.file {
        file.source_code_info = None;
    }
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(
        out_dir.join("pamir_descriptor.bin"),
        descriptors.encode_to_vec(),
    )?;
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
