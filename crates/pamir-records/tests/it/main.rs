//! Integration tests of `pamir-records`: each role's records opened
//! as a store, and the rules that hold across both roles.

mod control;
mod messages;
mod worker;

use std::{error::Error, fmt::Write, ops::Range};

use insta::assert_snapshot;
use pamir_database::{Database, Record, Records, Settings};
use pamir_records::{control::Control, worker::Worker};
use pamir_service_lifecycle::TestThreads;
use prost::Message;
use prost_types::FileDescriptorSet;
use tempfile::tempdir_in;

/// Each role's store opens as a new store at the newest schema version, so
/// each role's kinds and migrations pass the checks an open makes.
#[tokio::test(flavor = "current_thread")]
async fn opens_the_store_of_each_role() -> Result<(), Box<dyn Error>> {
    let directory = tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let threads = TestThreads::default();
    let mut seen = String::new();
    let control = Database::<Control>::open(
        &threads,
        "control-db",
        Settings::new(directory.path().join("control")),
    )
    .await;
    writeln!(
        seen,
        "control: {:?}",
        control
            .map(|(_, opened)| opened)
            .map_err(|error| error.to_string())
    )?;
    let worker = Database::<Worker>::open(
        &threads,
        "worker-db",
        Settings::new(directory.path().join("worker")),
    )
    .await;
    writeln!(
        seen,
        "worker: {:?}",
        worker
            .map(|(_, opened)| opened)
            .map_err(|error| error.to_string())
    )?;
    threads.finish().await;
    assert_snapshot!(seen, @"
    control: Ok(Opened { found: 0 })
    worker: Ok(Opened { found: 0 })
    ");
    Ok(())
}

/// Each role's `KINDS` names the fields of its schema's `Record` message,
/// so that the kinds the store keeps are the kinds the schema declares. `buf`
/// holds each kind's message, as the type of its field.
#[test]
fn names_the_kinds_the_schema_declares() -> Result<(), Box<dyn Error>> {
    let schema =
        FileDescriptorSet::decode(&include_bytes!(concat!(env!("OUT_DIR"), "/schema.binpb"))[..])?;
    for (package, kinds) in [
        (
            "pamir.records.control",
            <<Control as Records>::Record as Record>::KINDS,
        ),
        (
            "pamir.records.worker",
            <<Worker as Records>::Record as Record>::KINDS,
        ),
    ] {
        let mut declared: Vec<&str> = schema
            .file
            .iter()
            .filter(|file| file.package() == package)
            .flat_map(|file| &file.message_type)
            .filter(|message| message.name() == "Record")
            .flat_map(|message| &message.field)
            .map(|field| field.name())
            .collect();
        declared.sort_unstable();
        let mut named = kinds.to_vec();
        named.sort_unstable();
        if declared != named {
            return Err(format!(
                "{package}'s `Record` declares the kinds {declared:?}, and its `KINDS` names {named:?}"
            )
            .into());
        }
    }
    Ok(())
}

/// Each role's migrations have unique ids, in the form Rails and sqlx give
/// theirs: the UTC time the migration was written, as `YYYYMMDDHHMMSS`, an
/// underscore, and lowercase words joined by underscores, such as
/// `20261213120007_pod_labels`, so that two branches never give two
/// migrations one id. Their times need not ascend, since the list gives the
/// order. The form is held to examples too, so that the test refuses what it
/// should.
#[test]
fn names_each_migration_once_in_its_form() -> Result<(), Box<dyn Error>> {
    for (role, migrations) in [
        (Control::NAME, Control::MIGRATIONS),
        (Worker::NAME, Worker::MIGRATIONS),
    ] {
        for (index, migration) in migrations.iter().enumerate() {
            let id = migration.id();
            if !well_formed(id) {
                return Err(
                    format!("the {role} role's migration `{id}` is not in the form").into(),
                );
            }
            if migrations[..index].iter().any(|earlier| earlier.id() == id) {
                return Err(format!("the {role} role names the migration `{id}` twice").into());
            }
        }
    }
    let mut seen = String::new();
    for id in [
        "20261213120000_pods",
        "20261213120000_pods_in_namespaces",
        "",
        "pods",
        "2026-12-13T12:00Z-pods",
        "20261313120000_pods",
        "20261213120000_Pods",
        "20261213120000_pods__runs",
        "20261213120000_pods\nruns",
    ] {
        writeln!(seen, "{id:?}: {}", well_formed(id))?;
    }
    assert_snapshot!(seen, @r#"
    "20261213120000_pods": true
    "20261213120000_pods_in_namespaces": true
    "": false
    "pods": false
    "2026-12-13T12:00Z-pods": false
    "20261313120000_pods": false
    "20261213120000_Pods": false
    "20261213120000_pods__runs": false
    "20261213120000_pods\nruns": false
    "#);
    Ok(())
}

/// Whether `id` is in the form of a migration's id.
fn well_formed(id: &str) -> bool {
    let Some((time, words)) = id.split_once('_') else {
        return false;
    };
    let within = |digits: Range<usize>, low: u32, high: u32| {
        time.get(digits)
            .and_then(|digits| digits.parse::<u32>().ok())
            .is_some_and(|value| (low..=high).contains(&value))
    };
    time.len() == 14
        && time.bytes().all(|byte| byte.is_ascii_digit())
        && within(4..6, 1, 12)
        && within(6..8, 1, 31)
        && within(8..10, 0, 23)
        && within(10..12, 0, 59)
        && within(12..14, 0, 59)
        && words.split('_').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}
