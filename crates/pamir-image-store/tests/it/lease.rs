use std::{collections::BTreeMap, error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_image_store::lease::{
    CONTENT_RESOURCE, EXPIRE_LABEL, Expiry, INGEST_RESOURCE, LEASE_LABEL, Lease, LeaseId,
    LeaseKind, REPOSITORY_LABEL, filter, snapshot_resource, start_lease_id,
};

/// The labels of each kind of lease, each read back as the lease written,
/// the filter that lists each kind, and containerd's names for the three
/// types of resource a lease holds.
#[test]
fn each_kind_of_lease_as_labels() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for lease in [
        Lease::Start,
        Lease::Unpack,
        Lease::Upload {
            repository: "project-1/app".parse()?,
            expires: Expiry::from_unix(1_796_234_843),
        },
    ] {
        let labels = lease.labels();
        assert_eq!(Lease::read(&labels), Some(Ok(lease.clone())));
        writeln!(outcomes, "{lease:?}:")?;
        for (label, value) in labels {
            writeln!(outcomes, "  {label}={value}")?;
        }
    }
    for kind in [LeaseKind::Start, LeaseKind::Unpack, LeaseKind::Upload] {
        writeln!(outcomes, "{kind:?}: {}", filter(kind))?;
    }
    writeln!(outcomes, "a blob: {CONTENT_RESOURCE}")?;
    writeln!(outcomes, "an unfinished write: {INGEST_RESOURCE}")?;
    writeln!(outcomes, "a snapshot: {}", snapshot_resource("overlayfs"))?;
    assert_snapshot!(outcomes, @r#"
    Start:
      pamir.dev/lease=start
    Unpack:
      pamir.dev/lease=unpack
    Upload { repository: Repository("project-1/app"), expires: Expiry(1796234843) }:
      containerd.io/gc.expire=2026-12-02T18:07:23Z
      pamir.dev/lease=upload
      pamir.dev/repository=project-1/app
    Start: labels."pamir.dev/lease"==start
    Unpack: labels."pamir.dev/lease"==unpack
    Upload: labels."pamir.dev/lease"==upload
    a blob: content
    an unfinished write: ingests
    a snapshot: snapshots/overlayfs
    "#);
    Ok(())
}

/// A lease without the `pamir.dev/lease` label is not one Pamir made, and
/// reads as `None`, as a builder's lease does. A lease with the label is one
/// Pamir made: it reads as an error where its labels do not read, and as the
/// lease otherwise.
#[test]
fn a_lease_is_pamirs_by_its_label() -> Result<(), Box<dyn Error>> {
    let label = |label: &str, value: &str| (label.to_owned(), value.to_owned());
    let mut outcomes = String::new();
    for labels in [
        BTreeMap::new(),
        BTreeMap::from([label(EXPIRE_LABEL, "2026-12-02T18:07:23Z")]),
        BTreeMap::from([label(LEASE_LABEL, "build")]),
        BTreeMap::from([label(LEASE_LABEL, "")]),
        BTreeMap::from([
            label(LEASE_LABEL, "upload"),
            label(EXPIRE_LABEL, "2026-12-02T18:07:23Z"),
        ]),
        BTreeMap::from([
            label(LEASE_LABEL, "upload"),
            label(REPOSITORY_LABEL, "project-1/app"),
        ]),
        BTreeMap::from([
            label(LEASE_LABEL, "upload"),
            label(REPOSITORY_LABEL, "Project/app"),
            label(EXPIRE_LABEL, "2026-12-02T18:07:23Z"),
        ]),
        BTreeMap::from([
            label(LEASE_LABEL, "upload"),
            label(REPOSITORY_LABEL, "project-1/app"),
            label(EXPIRE_LABEL, "tomorrow"),
        ]),
        BTreeMap::from([
            label(LEASE_LABEL, "start"),
            label("example.com/owner", "web"),
        ]),
    ] {
        match Lease::read(&labels) {
            None => writeln!(outcomes, "{labels:?}: not made by Pamir")?,
            Some(Ok(lease)) => writeln!(outcomes, "{labels:?}: {lease:?}")?,
            Some(Err(error)) => writeln!(outcomes, "{labels:?}: {error}")?,
        }
    }
    assert_snapshot!(outcomes, @r#"
    {}: not made by Pamir
    {"containerd.io/gc.expire": "2026-12-02T18:07:23Z"}: not made by Pamir
    {"pamir.dev/lease": "build"}: the lease's `pamir.dev/lease` label is not a kind of lease
    {"pamir.dev/lease": ""}: the lease's `pamir.dev/lease` label is not a kind of lease
    {"containerd.io/gc.expire": "2026-12-02T18:07:23Z", "pamir.dev/lease": "upload"}: the upload's lease has no `pamir.dev/repository` label with a repository's name
    {"pamir.dev/lease": "upload", "pamir.dev/repository": "project-1/app"}: the upload's lease has no `containerd.io/gc.expire` label with the time it ends
    {"containerd.io/gc.expire": "2026-12-02T18:07:23Z", "pamir.dev/lease": "upload", "pamir.dev/repository": "Project/app"}: the upload's lease has no `pamir.dev/repository` label with a repository's name
    {"containerd.io/gc.expire": "tomorrow", "pamir.dev/lease": "upload", "pamir.dev/repository": "project-1/app"}: the upload's lease has no `containerd.io/gc.expire` label with the time it ends
    {"example.com/owner": "web", "pamir.dev/lease": "start"}: Start
    "#);
    Ok(())
}

/// A lease's end is written as RFC 3339 in UTC, the form containerd reads,
/// and read back from exactly that form. 951782400 is a leap day in a year
/// that divides by 400, and 2100 has none.
#[test]
fn a_lease_ends_at_a_time_in_utc() -> Result<(), Box<dyn Error>> {
    let mut outcomes = String::new();
    for seconds in [
        0,
        951_782_400,
        1_796_234_843,
        4_107_542_399,
        253_402_300_799,
        u64::MAX,
    ] {
        let expiry = Expiry::from_unix(seconds);
        let text = expiry.to_string();
        assert_eq!(text.parse::<Expiry>()?, expiry);
        writeln!(outcomes, "{seconds}: {text} {}", expiry.unix())?;
    }
    for text in [
        "2026-12-02T18:07:23+01:00",
        "2026-02-30T00:00:00Z",
        "2026-12-02 18:07:23Z",
        "2100-02-29T00:00:00Z",
        "2026-12-02T18:07:23.5Z",
        "2026-12-02T24:00:00Z",
        "2026-13-02T18:07:23Z",
        "2026-00-02T18:07:23Z",
        "2026-12-00T18:07:23Z",
        "1969-12-31T23:59:59Z",
        "0000-01-01T00:00:00Z",
        "+026-12-02T18:07:23Z",
        "2026-12-02t18:07:23z",
        "2026-12-02T18:07:23",
        "",
    ] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<Expiry>())?;
    }
    assert_snapshot!(outcomes, @r#"
    0: 1970-01-01T00:00:00Z 0
    951782400: 2000-02-29T00:00:00Z 951782400
    1796234843: 2026-12-02T18:07:23Z 1796234843
    4107542399: 2100-02-28T23:59:59Z 4107542399
    253402300799: 9999-12-31T23:59:59Z 253402300799
    18446744073709551615: 9999-12-31T23:59:59Z 253402300799
    "2026-12-02T18:07:23+01:00": Err(ExpiryError)
    "2026-02-30T00:00:00Z": Err(ExpiryError)
    "2026-12-02 18:07:23Z": Err(ExpiryError)
    "2100-02-29T00:00:00Z": Err(ExpiryError)
    "2026-12-02T18:07:23.5Z": Err(ExpiryError)
    "2026-12-02T24:00:00Z": Err(ExpiryError)
    "2026-13-02T18:07:23Z": Err(ExpiryError)
    "2026-00-02T18:07:23Z": Err(ExpiryError)
    "2026-12-00T18:07:23Z": Err(ExpiryError)
    "1969-12-31T23:59:59Z": Err(ExpiryError)
    "0000-01-01T00:00:00Z": Err(ExpiryError)
    "+026-12-02T18:07:23Z": Err(ExpiryError)
    "2026-12-02t18:07:23z": Err(ExpiryError)
    "2026-12-02T18:07:23": Err(ExpiryError)
    "": Err(ExpiryError)
    "#);
    Ok(())
}

/// A lease's id travels as a header with every call made under the lease,
/// so it holds only what a header's value may.
#[test]
fn a_lease_id_is_safe_in_a_header() -> Result<(), Box<dyn Error>> {
    assert_eq!(start_lease_id(), "pamir-start".parse()?);
    let mut outcomes = String::new();
    for text in ["pamir-start", "Unpack_3.a", "", "a b", "a/b", "a\n", "é"] {
        writeln!(outcomes, "{text:?}: {:?}", text.parse::<LeaseId>())?;
    }
    writeln!(
        outcomes,
        "76: {}",
        "l".repeat(76).parse::<LeaseId>().is_ok()
    )?;
    writeln!(outcomes, "77: {:?}", "l".repeat(77).parse::<LeaseId>())?;
    assert_snapshot!(outcomes, @r#"
    "pamir-start": Ok(LeaseId("pamir-start"))
    "Unpack_3.a": Ok(LeaseId("Unpack_3.a"))
    "": Err(LeaseIdError)
    "a b": Err(LeaseIdError)
    "a/b": Err(LeaseIdError)
    "a\n": Err(LeaseIdError)
    "é": Err(LeaseIdError)
    76: true
    77: Err(LeaseIdError)
    "#);
    Ok(())
}
