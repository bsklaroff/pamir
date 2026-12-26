//! The migrations of the control role's records, in order: the history of its
//! schema, which the control store follows. A migration's place is its schema
//! version, from 1, and the list's order is the order migrations run in.
//!
//! `pamir-dev new-migration control` appends a migration, with the time it was
//! written in its id, and registers the role's schema as it stands, in
//! `schemas/control`. `migration!` gives the migration with its id and the hash
//! of the schema it registered. A migration merged to `main` is never edited
//! or moved, and a change that the latest migration's builds could not read
//! whole needs a new one, which `just proto` checks. A comment above each
//! migration names its change.

use pamir_database::Migration;

include!(concat!(env!("OUT_DIR"), "/control_migrations.rs"));

/// Every migration of the control role's records, in order.
pub(crate) const MIGRATIONS: &[Migration] = &[
    // The control role's first schema, with no kind.
    migration!("20261213131243_initial_empty_schema"),
    // Adds the kinds of Pamir's config, of pods and their specs, and of the
    // statuses a worker reports.
    migration!("20261216222347_config_pods_and_statuses"),
    // Adds whether the relay has answered for the published ports to a
    // worker's status.
    migration!("20261227005149_ports_answered"),
];
