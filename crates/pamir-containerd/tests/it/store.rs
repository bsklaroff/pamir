use std::fmt::Write;

use insta::assert_snapshot;
use pamir_containerd::store::{judge, store};

use crate::{Outcome, Rig, SNAPSHOTTER};

/// Pamir asks containerd where its store is, so that it checks the reserve
/// on the directories containerd writes. A snapshotter containerd lacks, or
/// one that did not load, is refused.
#[tokio::test]
async fn containerd_reports_where_it_keeps_its_store() -> Outcome {
    let rig = Rig::start().await?;
    let found = store(&rig.containerd, SNAPSHOTTER).await?;
    let mut outcomes = String::new();
    for (name, directory) in [("content", &found.content), ("snapshots", &found.snapshots)] {
        writeln!(
            outcomes,
            "{name}: {:?}, a directory: {}",
            directory.file_name().unwrap_or_default(),
            directory.is_dir()
        )?;
    }
    writeln!(outcomes, "sharing: {}", found.sharing)?;
    assert_snapshot!(outcomes, @r#"
    content: "io.containerd.content.v1.content", a directory: true
    snapshots: "io.containerd.snapshotter.v1.overlayfs", a directory: true
    sharing: shared
    "#);

    let missing = store(&rig.containerd, "pamir").await;
    assert_snapshot!(
        missing.err().ok_or("found")?,
        @"containerd reported no plugin `pamir` of type `io.containerd.snapshotter.v1`"
    );
    let not_loaded = store(&rig.containerd, "devmapper").await;
    assert_snapshot!(
        not_loaded.err().ok_or("found")?,
        @"containerd's plugin `devmapper` of type `io.containerd.snapshotter.v1` did not load: devmapper not configured: skip plugin"
    );
    Ok(())
}

/// A containerd of a release before 2.4, the release Pamir is run on, is
/// refused, whatever its patch, and so is one of major version 1 alone. A
/// newer one is used with a warning, and so is one whose version does not
/// read.
#[test]
fn an_older_containerd_is_refused() -> Outcome {
    let mut outcomes = String::new();
    for version in [
        "v1.7.30", "2.3.9", "v1", "v2.4.0", "v2.4.1", "2.4.1", "v2.5.0", "v3.0.0", "v2", "nightly",
        "",
    ] {
        writeln!(outcomes, "{version:?}: {:?}", judge(version))?;
    }
    assert_snapshot!(outcomes, @r#"
    "v1.7.30": Refused
    "2.3.9": Refused
    "v1": Refused
    "v2.4.0": Used
    "v2.4.1": Used
    "2.4.1": Used
    "v2.5.0": UsedWithWarning
    "v3.0.0": UsedWithWarning
    "v2": UsedWithWarning
    "nightly": UsedWithWarning
    "": UsedWithWarning
    "#);
    Ok(())
}
