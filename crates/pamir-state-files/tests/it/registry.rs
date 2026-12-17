use std::{error::Error, fmt::Write, path::PathBuf, str};

use insta::assert_snapshot;
use pamir_identifiers as name;
use pamir_state_files::registry::{Key, Limits, Machine, MachineParts, Namespace};
use serde_json::{Value, json};

use crate::{changed, cut_at_every_length, each_field_added_and_removed};

/// The exact bytes of a namespace's file for the registry, read back. It
/// names no containerd namespace: the registry works that out. A namespace
/// with no key has a file all the same, with an empty list.
#[test]
fn a_namespaces_file_as_bytes() -> Result<(), Box<dyn Error>> {
    let yaac = Namespace::new(
        "yaac".parse()?,
        vec![
            Key {
                id: "2026-12".to_owned(),
                key: "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA\n-----END PUBLIC KEY-----\n"
                    .to_owned(),
            },
            Key {
                id: "2026-11".to_owned(),
                key: "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEB\n-----END PUBLIC KEY-----\n"
                    .to_owned(),
            },
        ],
        Limits {
            push_bytes: None,
            repository_bytes: Some(20 * 1024 * 1024 * 1024),
            namespace_bytes: None,
        },
    )?;
    let bytes = yaac.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "namespace": "yaac",
      "keys": [
        {
          "id": "2026-11",
          "key": "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEB\n-----END PUBLIC KEY-----\n"
        },
        {
          "id": "2026-12",
          "key": "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA\n-----END PUBLIC KEY-----\n"
        }
      ],
      "limits": {
        "push_bytes": null,
        "repository_bytes": 21474836480,
        "namespace_bytes": null
      }
    }
    "#);
    assert_eq!(Namespace::read(&bytes, &"yaac".parse()?)?, yaac);

    let keyless = Namespace::new("test-1".parse()?, Vec::new(), Limits::default())?;
    let bytes = keyless.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "namespace": "test-1",
      "keys": [],
      "limits": {
        "push_bytes": null,
        "repository_bytes": null,
        "namespace_bytes": null
      }
    }
    "#);
    assert_eq!(Namespace::read(&bytes, &"test-1".parse()?)?, keyless);

    let mut outcomes = String::new();
    let key = |id: &str, key: &str| Key {
        id: id.to_owned(),
        key: key.to_owned(),
    };
    for (what, keys) in [
        ("two keys under one id", vec![key("a", "1"), key("a", "2")]),
        ("a key with no id", vec![key("", "1")]),
        ("an id with no key", vec![key("a", "")]),
        ("an id with a newline", vec![key("a\n", "1")]),
        ("a key with a NUL", vec![key("a", "1\0")]),
    ] {
        writeln!(
            outcomes,
            "{what}: {:?}",
            Namespace::new("yaac".parse()?, keys, Limits::default())
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    two keys under one id: Err(Repeated { set: "keys", entry: "a" })
    a key with no id: Err(Key)
    an id with no key: Err(Key)
    an id with a newline: Err(Key)
    a key with a NUL: Err(Key)
    "#);
    Ok(())
}

/// The reader refuses a namespace's file that says anything pamird could not
/// have written, and one cut short at any byte.
#[test]
fn namespaces_files_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let bytes = Namespace::new(
        "yaac".parse()?,
        vec![
            Key {
                id: "a".to_owned(),
                key: "1".to_owned(),
            },
            Key {
                id: "b".to_owned(),
                key: "2".to_owned(),
            },
        ],
        Limits {
            push_bytes: Some(1),
            repository_bytes: Some(2),
            namespace_bytes: Some(3),
        },
    )?
    .write()?;
    let namespace: name::Namespace = "yaac".parse()?;
    let read = |bytes: &[u8]| Namespace::read(bytes, &namespace);
    assert_snapshot!(each_field_added_and_removed(&bytes, read)?, @"
    /surprise added: refused
    /keys removed: refused
    /limits removed: refused
    /namespace removed: refused
    /version removed: malformed
    /keys/0/surprise added: refused
    /keys/0/id removed: refused
    /keys/0/key removed: refused
    /keys/1/surprise added: refused
    /keys/1/id removed: refused
    /keys/1/key removed: refused
    /limits/surprise added: refused
    /limits/namespace_bytes removed: refused
    /limits/push_bytes removed: refused
    /limits/repository_bytes removed: refused
    ");

    let mut with_containerd: Value = serde_json::from_slice(&bytes)?;
    with_containerd
        .as_object_mut()
        .ok_or("the file is an object")?
        .insert("containerd_namespace".to_owned(), json!("pamir-yaac"));
    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "keys out of order",
            changed(&bytes, "/keys/0/id", json!("c"))?,
        ),
        (
            "a containerd namespace",
            serde_json::to_vec(&with_containerd)?,
        ),
        (
            "a limit below zero",
            changed(&bytes, "/limits/push_bytes", json!(-1))?,
        ),
        (
            "version 2 of the registry's files",
            changed(&bytes, "/version", json!(2))?,
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    keys out of order: Err(Refused { run_number: None, reason: "a field is not written as this version writes it" })
    a containerd namespace: Err(Refused { run_number: None, reason: "unknown field `containerd_namespace`, expected one of `version`, `namespace`, `keys`, `limits` at line 1 column 23" })
    a limit below zero: Err(Refused { run_number: None, reason: "invalid value: integer `-1`, expected u64 at line 14 column 20" })
    version 2 of the registry's files: Err(Version { found: 2, read: 1 })
    "#);

    cut_at_every_length(&bytes, read)?;
    Ok(())
}

/// The exact bytes of the machine's file for the registry: the image store's
/// reserve, and the two directories where containerd keeps its content and
/// its snapshots.
#[test]
fn the_machines_file_as_bytes() -> Result<(), Box<dyn Error>> {
    let machine = Machine::new(MachineParts {
        reserve_bytes: 5_000_000_000,
        content_directory: PathBuf::from("/var/lib/containerd/io.containerd.content.v1.content"),
        snapshots_directory: PathBuf::from(
            "/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs",
        ),
    })?;
    let bytes = machine.write()?;
    assert_snapshot!(str::from_utf8(&bytes)?, @r#"
    {
      "version": 1,
      "reserve_bytes": 5000000000,
      "content_directory": "/var/lib/containerd/io.containerd.content.v1.content",
      "snapshots_directory": "/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs"
    }
    "#);
    assert_eq!(Machine::read(&bytes)?, machine);

    let mut outcomes = String::new();
    for (what, path) in [
        ("a relative path", "var/lib/containerd".to_owned()),
        ("a path with ..", "/var/lib/../containerd".to_owned()),
        ("a path of 4,096 bytes", format!("/{}", "a".repeat(4095))),
        ("a path with a NUL", "/var/lib/a\0b".to_owned()),
    ] {
        writeln!(
            outcomes,
            "{what}: {:?}",
            Machine::new(MachineParts {
                reserve_bytes: 1,
                content_directory: PathBuf::from(path),
                snapshots_directory: PathBuf::from("/var"),
            })
        )?;
    }
    assert_snapshot!(outcomes, @r#"
    a relative path: Err(Path { field: "content_directory" })
    a path with ..: Err(Path { field: "content_directory" })
    a path of 4,096 bytes: Err(Path { field: "content_directory" })
    a path with a NUL: Err(Path { field: "content_directory" })
    "#);
    Ok(())
}

/// The reader refuses a machine's file that says anything pamird could not
/// have written, and one cut short at any byte.
#[test]
fn machines_files_the_reader_refuses() -> Result<(), Box<dyn Error>> {
    let bytes = Machine::new(MachineParts {
        reserve_bytes: 5_000_000_000,
        content_directory: PathBuf::from("/var/lib/containerd/content"),
        snapshots_directory: PathBuf::from("/var/lib/containerd/snapshots"),
    })?
    .write()?;
    assert_snapshot!(each_field_added_and_removed(&bytes, Machine::read)?, @"
    /surprise added: refused
    /content_directory removed: refused
    /reserve_bytes removed: refused
    /snapshots_directory removed: refused
    /version removed: malformed
    ");

    let mut outcomes = String::new();
    for (what, changed) in [
        (
            "a directory with ..",
            changed(&bytes, "/content_directory", json!("/var/lib/../content"))?,
        ),
        (
            "a reserve with a fraction",
            changed(&bytes, "/reserve_bytes", json!(5e9))?,
        ),
    ] {
        writeln!(outcomes, "{what}: {:?}", Machine::read(&changed))?;
    }
    assert_snapshot!(outcomes, @r#"
    a directory with ..: Err(Refused { run_number: None, reason: "`content_directory`: a host path is absolute, of at most 4095 bytes with no NUL, and no part of it is empty, `.`, or `..`" })
    a reserve with a fraction: Err(Refused { run_number: None, reason: "invalid type: floating point `5000000000.0`, expected u64 at line 3 column 31" })
    "#);

    cut_at_every_length(&bytes, Machine::read)?;
    Ok(())
}
