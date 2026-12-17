//! The migrations of the worker role's records, in order: the history of its
//! schema, which the worker store follows. A migration's place is its schema
//! version, from 1, and the list's order is the order migrations run in.
//!
//! `pamir-dev new-migration worker` appends a migration, with the time it was
//! written in its id, and registers the role's schema as it stands, in
//! `schemas/worker`. `migration!` gives the migration with its id and the hash
//! of the schema it registered. A migration merged to `main` is never edited
//! or moved, and a change that the latest migration's builds could not read
//! whole needs a new one, which `just proto` checks. A comment above each
//! migration names its change.

use pamir_database::Migration;

include!(concat!(env!("OUT_DIR"), "/worker_migrations.rs"));

/// Every migration of the worker role's records, in order.
pub(crate) const MIGRATIONS: &[Migration] = &[
    // The worker role's first schema, with no kind.
    migration!("20261213131243_initial_empty_schema"),
    // Adds the kinds of the machine's counters, of blocks of addresses and of
    // host ids, of the config the worker holds, and of pods, their specs, and
    // their runs.
    migration!("20261216222348_machine_config_pods_and_runs"),
];
