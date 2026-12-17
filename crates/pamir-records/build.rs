//! Generates the records' Rust code from the schema under `proto/`, and each
//! role's `migration!` from the schemas its migrations registered.
//!
//! The schema is compiled by protox, a protobuf compiler that is a Rust
//! library, so a build needs no `protoc` on the machine. The compiled schema is
//! also written whole, for the test that holds each role's `KINDS` to its
//! `Record` message.
//!
//! The three packages are generated into one tree of modules, `records.rs`,
//! in which each package is a module at the path its name gives. A role's
//! message that holds a shared message names it by that path, so the
//! packages are generated together. The worker API's crate names these
//! modules in place of generating them again.
//!
//! Each role's migrations registered their schemas under `schemas/<role>`, one
//! `buf` image a migration, named for its id. `migration!("<id>")` gives the
//! migration with that id and the SHA-256 hash of its image, as committed, so
//! a list that names an id with no image does not compile.

use std::{
    env,
    error::Error,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
};

use prost::Message;
use sha2::{Digest, Sha256};

const PROTO_ROOT: &str = "proto";

/// Where each role's migrations registered their schemas.
const SCHEMAS: &str = "schemas";

/// The roles, each with a directory of registered schemas.
const ROLES: [&str; 2] = ["control", "worker"];

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={PROTO_ROOT}");
    println!("cargo::rerun-if-changed={SCHEMAS}");
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let mut files = Vec::new();
    find_schema_files(Path::new(PROTO_ROOT), &mut files)?;
    files.sort();
    let descriptors = protox::compile(&files, [PROTO_ROOT])?;
    fs::write(out_dir.join("schema.binpb"), descriptors.encode_to_vec())?;
    prost_build::Config::new()
        .include_file("records.rs")
        .compile_fds(descriptors)?;
    for role in ROLES {
        fs::write(
            out_dir.join(format!("{role}_migrations.rs")),
            migration_macro(role, &Path::new(SCHEMAS).join(role))?,
        )?;
    }
    Ok(())
}

/// The source of a role's `migration!`, with an arm for each image in
/// `directory`.
fn migration_macro(role: &str, directory: &Path) -> Result<String, Box<dyn Error>> {
    let mut images = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "binpb")
            && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
        {
            images.push((id.to_owned(), Sha256::digest(fs::read(&path)?)));
        }
    }
    images.sort();
    let mut source = format!(
        "/// A migration of the {role} role by its id, with the SHA-256 hash of the\n\
         /// schema it registered in `schemas/{role}`.\n\
         macro_rules! migration {{\n"
    );
    for (id, hash) in images {
        writeln!(source, "    ({id:?}) => {{")?;
        write!(source, "        ::pamir_database::Migration::new({id:?}, [")?;
        for byte in hash {
            write!(source, "{byte}, ")?;
        }
        writeln!(source, "])")?;
        writeln!(source, "    }};")?;
    }
    source.push_str("}\n");
    Ok(source)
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
