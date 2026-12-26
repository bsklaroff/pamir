//! Development commands for Pamir's repository, which the `justfile` runs.

mod records;
mod reference;

use std::{error::Error, fs, path::Path, process::ExitCode};

use clap::{Parser, Subcommand};
use reference::{Imports, Page};

/// Development commands for Pamir's repository.
#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write the reference pages from the comments in the schemas: the API's,
    /// and the internal ones of pamird's records and of the worker, relay, and
    /// registry APIs.
    GenerateReferences {
        /// Write nothing, and fail if a page on disk is out of date.
        #[arg(long)]
        check: bool,
    },
    /// Fail if a role's records are not held by the schemas its migrations
    /// registered.
    CheckRecords,
    /// Add a migration to the end of a role's list, named for the time and the
    /// words, and register the role's schema for it.
    NewMigration {
        /// The role whose records it migrates.
        role: records::Role,
        /// The words that say what it changes, such as `pod-labels`.
        words: String,
        /// The comment above it, which says what it changes. Without one, the
        /// comment asks for one.
        #[arg(long)]
        comment: Option<String>,
    },
    /// Register a role's schema again for its latest migration, one that has
    /// not reached `main`.
    RegisterSchema {
        /// The role whose schema it registers.
        role: records::Role,
    },
}

/// The repository's root, which holds the schema and the documentation.
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Where the API's reference is kept, from the repository's root.
const API_REFERENCE: &str = "docs/reference/api.md";

/// Where the reference of the records' schema is kept, from the repository's
/// root.
const RECORDS_REFERENCE: &str = "docs/reference/internals/records-schema.md";

/// Where the reference of the worker API is kept, from the repository's root.
const WORKER_API_REFERENCE: &str = "docs/reference/internals/worker-api-schema.md";

/// Where the reference of the relay API is kept, from the repository's root.
const RELAY_API_REFERENCE: &str = "docs/reference/internals/relay-api-schema.md";

/// Where the reference of the registry API is kept, from the repository's
/// root.
const REGISTRY_API_REFERENCE: &str = "docs/reference/internals/registry-api-schema.md";

/// The paragraph under the title of the records' schema.
const RECORDS_INTRODUCTION: &str = "The messages of pamird's records, generated from the comments \
     in their schema.\n[Records](records.md) describes how each role stores them.";

/// The paragraph under the title of the worker API's schema.
const WORKER_API_INTRODUCTION: &str = "The calls and messages of the worker API, generated from \
     the comments in its schema.\n[Worker API](worker-api.md) describes how the two roles use them. \
     The records that they carry are in\n[Records schema](records-schema.md).";

/// The paragraph under the title of the relay API's schema.
const RELAY_API_INTRODUCTION: &str = "The calls and messages of the relay API, generated from the \
     comments in its schema.\n[Relay API](relay-api.md) describes how pamird and the relay use them.";

/// The paragraph under the title of the registry API's schema.
const REGISTRY_API_INTRODUCTION: &str = "The calls and messages of the registry API, generated \
     from the comments in its schema.\n[Registry API](registry-api.md) describes how pamird and the \
     registry use them.";

#[expect(
    clippy::print_stderr,
    reason = "a command, which reports to its terminal"
)]
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the command the arguments name.
#[expect(
    clippy::print_stderr,
    reason = "a command, which reports to its terminal"
)]
fn run() -> Result<(), Box<dyn Error>> {
    let root = Path::new(ROOT);
    match Arguments::parse().command {
        Command::GenerateReferences { check } => generate_references(root, check),
        Command::CheckRecords => records::check(root),
        Command::NewMigration {
            role,
            words,
            comment,
        } => {
            let id = records::new_migration(root, role, &words, comment.as_deref())?;
            eprintln!(
                "added {id}, and registered its schema. Give it a function if stored records have to \
                 change"
            );
            Ok(())
        }
        Command::RegisterSchema { role } => {
            let id = records::register_schema(root, role)?;
            eprintln!("registered the schema again for {id}");
            Ok(())
        }
    }
}

/// Writes each reference page, or with `check` fails unless each one on disk
/// is what its schema generates. One that is missing is not.
fn generate_references(root: &Path, check: bool) -> Result<(), Box<dyn Error>> {
    let records = root.join("crates/pamir-records/proto");
    let pages = [
        (
            API_REFERENCE,
            Page {
                title: "API",
                introduction: None,
                root: root.join("proto"),
                imports: None,
            },
        ),
        (
            RECORDS_REFERENCE,
            Page {
                title: "Records schema",
                introduction: Some(RECORDS_INTRODUCTION),
                root: records.clone(),
                imports: None,
            },
        ),
        (
            WORKER_API_REFERENCE,
            Page {
                title: "Worker API schema",
                introduction: Some(WORKER_API_INTRODUCTION),
                root: root.join("crates/pamir-worker-api/proto"),
                imports: Some(Imports {
                    root: records,
                    page: "records-schema.md",
                }),
            },
        ),
        (
            RELAY_API_REFERENCE,
            Page {
                title: "Relay API schema",
                introduction: Some(RELAY_API_INTRODUCTION),
                root: root.join("crates/pamir-relay-api/proto"),
                imports: None,
            },
        ),
        (
            REGISTRY_API_REFERENCE,
            Page {
                title: "Registry API schema",
                introduction: Some(REGISTRY_API_INTRODUCTION),
                root: root.join("crates/pamir-registry-api/proto"),
                imports: None,
            },
        ),
    ];
    for (name, page) in pages {
        let reference = reference::generate(&page)?;
        let path = root.join(name);
        if !check {
            fs::write(path, reference)?;
        } else if fs::read_to_string(path).ok().as_ref() != Some(&reference) {
            return Err(format!("{name} is out of date, run `just generate`").into());
        }
    }
    Ok(())
}
