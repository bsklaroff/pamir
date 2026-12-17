use std::{
    error::Error,
    fmt::Write,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
};

use insta::assert_snapshot;
use pamir_worker::directories::{Found, Ids, changes, ids, make_directories};
use tempfile::tempdir;

/// The relay's numbers come from `/etc/passwd` and `/etc/group`, and a
/// machine without the relay's user is refused with the reason. Each
/// directory gets the changes it needs: a missing one is made, owned, and
/// given its mode, a wrong owner or mode is corrected, and a path that holds
/// a file is refused, since pamird removes no file.
#[test]
fn decides_the_changes_to_each_directory() -> Result<(), Box<dyn Error>> {
    let mut decided = String::new();
    let passwd = "root:x:0:0:root:/root:/bin/sh\npamir-relay:x:998:997::/:/usr/sbin/nologin\n";
    let group = "root:x:0:\npamir-relay:x:997:\n";
    let relay = ids(passwd, group)?;
    writeln!(decided, "{relay:?}")?;
    writeln!(
        decided,
        "no user: {:?}",
        ids("root:x:0:0::/:/bin/sh\n", group)
    )?;
    let right = |user, group, mode| Found::Directory { user, group, mode };
    for (case, found) in [
        ("a new boot", [Found::Missing; 5]),
        (
            "as they should be",
            [
                right(0, 0, 0o40755),
                right(0, 0, 0o40755),
                right(0, 997, 0o40750),
                right(0, 0, 0o40700),
                right(998, 997, 0o40750),
            ],
        ),
        (
            "a wrong owner and a wrong mode",
            [
                right(0, 0, 0o40755),
                right(0, 0, 0o40755),
                right(0, 0, 0o40750),
                right(0, 0, 0o40755),
                right(998, 997, 0o40750),
            ],
        ),
        (
            "a file where a directory goes",
            [
                right(0, 0, 0o40755),
                Found::Other,
                Found::Missing,
                Found::Missing,
                Found::Missing,
            ],
        ),
    ] {
        writeln!(decided, "{case}: {:?}", changes(&found, relay))?;
    }
    assert_snapshot!(decided, @r#"
    Ids { root_user: 0, root_group: 0, relay_user: 998, relay_group: 997 }
    no user: Err(NoUser("user"))
    a new boot: Ok([Make("/run/pamir"), Own("/run/pamir", 0, 0), Mode("/run/pamir", 493), Make("/run/pamir/ns"), Own("/run/pamir/ns", 0, 0), Mode("/run/pamir/ns", 493), Make("/run/pamir/relay"), Own("/run/pamir/relay", 0, 997), Mode("/run/pamir/relay", 488), Make("/run/pamir/registry"), Own("/run/pamir/registry", 0, 0), Mode("/run/pamir/registry", 448), Make("/run/pamir/relay-status"), Own("/run/pamir/relay-status", 998, 997), Mode("/run/pamir/relay-status", 488)])
    as they should be: Ok([])
    a wrong owner and a wrong mode: Ok([Own("/run/pamir/relay", 0, 997), Mode("/run/pamir/registry", 448)])
    a file where a directory goes: Err(Directory(NotDirectory("/run/pamir/ns")))
    "#);
    Ok(())
}

/// The directories made under a temporary root that holds `run`, as a
/// machine does, each with its mode whatever the umask. A second run puts
/// back a mode that was changed, and keeps a directory's file. A link where
/// a directory goes is refused and not followed, so the directory it names
/// keeps its mode.
#[test]
fn makes_the_directories_under_a_root() -> Result<(), Box<dyn Error>> {
    let root = tempdir()?;
    fs::create_dir(root.path().join("run"))?;
    let metadata = fs::metadata(root.path())?;
    let ids = Ids {
        root_user: metadata.uid(),
        root_group: metadata.gid(),
        relay_user: metadata.uid(),
        relay_group: metadata.gid(),
    };
    make_directories(root.path(), ids)?;
    fs::write(root.path().join("run/pamir/relay/machine.json"), "{}")?;
    fs::set_permissions(
        root.path().join("run/pamir/registry"),
        fs::Permissions::from_mode(0o755),
    )?;
    make_directories(root.path(), ids)?;
    let mut made = String::new();
    for path in [
        "run/pamir",
        "run/pamir/ns",
        "run/pamir/relay",
        "run/pamir/registry",
        "run/pamir/relay-status",
    ] {
        let mode = fs::metadata(root.path().join(path))?.permissions().mode() & 0o7777;
        writeln!(made, "{mode:o} {path}")?;
    }
    writeln!(
        made,
        "kept: {}",
        fs::read_to_string(root.path().join("run/pamir/relay/machine.json"))?
    )?;
    let linked = tempdir()?;
    fs::create_dir_all(linked.path().join("run/pamir"))?;
    fs::create_dir(linked.path().join("elsewhere"))?;
    fs::set_permissions(
        linked.path().join("elsewhere"),
        fs::Permissions::from_mode(0o777),
    )?;
    symlink(
        linked.path().join("elsewhere"),
        linked.path().join("run/pamir/registry"),
    )?;
    let refused = match make_directories(linked.path(), ids) {
        Ok(()) => "made".to_owned(),
        Err(error) => error.to_string(),
    };
    let mode = fs::metadata(linked.path().join("elsewhere"))?
        .permissions()
        .mode()
        & 0o7777;
    writeln!(made, "a link: {refused}, the directory it names {mode:o}")?;
    assert_snapshot!(made, @"
    755 run/pamir
    755 run/pamir/ns
    750 run/pamir/relay
    700 run/pamir/registry
    750 run/pamir/relay-status
    kept: {}
    a link: /run/pamir/registry is not a directory, and pamird removes no file, the directory it names 777
    ");
    Ok(())
}
