use std::{
    error::Error,
    fmt::Write,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
};

use insta::assert_snapshot;
use pamir_worker::directories::{Found, Ids, changes, ids, make_directories};
use tempfile::tempdir;

/// The relay's group comes from `/etc/group`, and a machine without it is
/// refused with the reason. Each directory gets the changes it needs: a missing
/// one is made, owned, and given its mode, a wrong owner or mode is corrected,
/// and a path that holds a file is refused, since pamird removes no file.
#[test]
fn decides_the_changes_to_each_directory() -> Result<(), Box<dyn Error>> {
    let mut decided = String::new();
    let owners = ids("root:x:0:\npamir-relay:x:997:\n")?;
    writeln!(decided, "{owners:?}")?;
    writeln!(
        decided,
        "no group: {}",
        ids("root:x:0:\n").map_or_else(|error| error.to_string(), |ids| format!("{ids:?}"))
    )?;
    let right = |user, group, mode| Found::Directory { user, group, mode };
    for (case, found) in [
        ("a new boot", [Found::Missing; 2]),
        ("as they should be", [right(0, 0, 0o40755); 2]),
        (
            "a wrong owner and a wrong mode",
            [right(0, 997, 0o40755), right(0, 0, 0o40700)],
        ),
        (
            "a file where a directory goes",
            [right(0, 0, 0o40755), Found::Other],
        ),
    ] {
        writeln!(decided, "{case}: {:?}", changes(&found, owners))?;
    }
    assert_snapshot!(decided, @r#"
    Ids { root_user: 0, root_group: 0, relay_group: 997 }
    no group: the group `pamir-relay` is missing: `pamir install` makes it
    a new boot: Ok([Make("/run/pamir"), Own("/run/pamir", 0, 0), Mode("/run/pamir", 493), Make("/run/pamir/ns"), Own("/run/pamir/ns", 0, 0), Mode("/run/pamir/ns", 493)])
    as they should be: Ok([])
    a wrong owner and a wrong mode: Ok([Own("/run/pamir", 0, 0), Mode("/run/pamir/ns", 493)])
    a file where a directory goes: Err(NotDirectory("/run/pamir/ns"))
    "#);
    Ok(())
}

/// The directories made under a temporary root that the test owns, with its
/// own numbers for the owners. A second making keeps what is in them, and
/// corrects a mode. A link where a directory goes is refused, and nothing is
/// done to the directory it names.
#[test]
fn makes_and_corrects_the_directories() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    let run = root.path().join("run");
    fs::create_dir(&run)?;
    let own = fs::metadata(&run)?;
    let ids = Ids {
        root_user: own.uid(),
        root_group: own.gid(),
        relay_group: own.gid(),
    };
    make_directories(root.path(), ids)?;
    let namespaces = run.join("pamir/ns");
    fs::write(namespaces.join("kept"), "kept")?;
    fs::set_permissions(&namespaces, fs::Permissions::from_mode(0o700))?;
    make_directories(root.path(), ids)?;
    let mut made = String::new();
    for path in ["run/pamir", "run/pamir/ns"] {
        let mode = fs::metadata(root.path().join(path))?.permissions().mode() & 0o7777;
        writeln!(made, "{mode:o} {path}")?;
    }
    writeln!(made, "{}", fs::read_to_string(namespaces.join("kept"))?)?;
    let linked = tempdir()?;
    let elsewhere = linked.path().join("elsewhere");
    fs::create_dir_all(linked.path().join("run/pamir"))?;
    fs::create_dir(&elsewhere)?;
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o777))?;
    symlink(&elsewhere, linked.path().join("run/pamir/ns"))?;
    let refused = make_directories(linked.path(), ids)
        .map_or_else(|error| error.to_string(), |()| "made".to_owned());
    let mode = fs::metadata(&elsewhere)?.permissions().mode() & 0o7777;
    writeln!(made, "a link: {refused}, the directory it names {mode:o}")?;
    assert_snapshot!(made, @"
    755 run/pamir
    755 run/pamir/ns
    kept
    a link: /run/pamir/ns is not a directory, and pamird removes no file, the directory it names 777
    ");
    Ok(())
}
