//! Development commands for Pamir's repository, which the `justfile` runs.

mod api_reference;
mod records;

use std::{error::Error, fs, path::Path, process::ExitCode};

use clap::{Parser, Subcommand};

/// Development commands for Pamir's repository.
#[derive(Parser)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write the API's reference from the comments in its schema.
    GenerateApiReference {
        /// Write nothing, and fail if the reference on disk is out of date.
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
        Command::GenerateApiReference { check } => generate_api_reference(root, check),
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

/// Writes the API's reference, or with `check` fails unless the one on disk
/// is what the schema generates. One that is missing is not.
fn generate_api_reference(root: &Path, check: bool) -> Result<(), Box<dyn Error>> {
    let reference = api_reference::generate(&root.join("proto"))?;
    let path = root.join(API_REFERENCE);
    if !check {
        fs::write(path, reference)?;
    } else if fs::read_to_string(path).ok().as_ref() != Some(&reference) {
        return Err(format!("{API_REFERENCE} is out of date, run `just generate`").into());
    }
    Ok(())
}
