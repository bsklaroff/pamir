//! The three kinds of lease Pamir keeps in a containerd namespace, the
//! labels that mark each, the filters that list them, and containerd's names
//! for the types of resource a lease holds.
//!
//! A lease keeps the blobs and snapshots made under it from containerd's
//! garbage collector. A builder's own leases carry none of Pamir's labels,
//! and [`Lease::read`] tells them from the leases Pamir made. See
//! `docs/reference/internals/image-store.md`.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
    iter,
    str::FromStr,
};

use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::record::Repository;

/// The label that marks a lease Pamir made. The label's value is the lease's
/// kind: `start`, `unpack`, or `upload`.
pub const LEASE_LABEL: &str = "pamir.dev/lease";

/// The label that carries the repository of an upload's lease.
pub const REPOSITORY_LABEL: &str = "pamir.dev/repository";

/// containerd's own label that carries the time a lease ends.
/// containerd's collector removes the lease after that time.
pub const EXPIRE_LABEL: &str = "containerd.io/gc.expire";

/// containerd's name for the type of a blob that a lease holds. The blob's
/// digest is the resource's id.
pub const CONTENT_RESOURCE: &str = "content";

/// containerd's name for the type of an unfinished write of a blob that a
/// lease holds. The write's reference is the resource's id.
pub const INGEST_RESOURCE: &str = "ingests";

/// containerd's name for the type of a snapshot that a lease holds:
/// `snapshots/` and the snapshotter's name. The snapshot's key is the
/// resource's id.
pub fn snapshot_resource(snapshotter: &str) -> String {
    format!("snapshots/{snapshotter}")
}

/// A lease's id: 1 to 76 ASCII letters, digits, `-`, `_`, and `.`.
///
/// The client sends the id as a header with every call made under the lease,
/// so the id holds nothing a header's value could not. containerd's metadata
/// store asks only that a lease's id is not empty, and its lease service
/// makes up an id for an empty one. Pamir holds it to the length of
/// containerd's identifiers, the names of its other records, so that no id
/// Pamir gives is longer than a name containerd takes elsewhere.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(Box<str>);

impl LeaseId {
    /// The most bytes a lease's id has.
    pub const MAXIMUM_LENGTH: usize = 76;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not a lease's id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseIdError;

impl Display for LeaseIdError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a lease's id has 1 to {} ASCII letters, digits, `-`, `_`, and `.`",
            LeaseId::MAXIMUM_LENGTH
        )
    }
}

impl Error for LeaseIdError {}

impl FromStr for LeaseId {
    type Err = LeaseIdError;

    fn from_str(text: &str) -> Result<Self, LeaseIdError> {
        let is_id = (1..=Self::MAXIMUM_LENGTH).contains(&text.len())
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if is_id {
            Ok(Self(text.into()))
        } else {
            Err(LeaseIdError)
        }
    }
}

impl Display for LeaseId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The id of a namespace's start lease. A lease belongs to one containerd
/// namespace, so every namespace's start lease has this id. One lease holds
/// every start's writable layer, since a lease made and deleted for each
/// start would slow every start down.
pub fn start_lease_id() -> LeaseId {
    LeaseId("pamir-start".into())
}

/// The time a lease ends, in whole seconds since the Unix epoch.
///
/// The time is written and read as RFC 3339 in UTC, `2026-12-02T18:07:23Z`,
/// the form containerd reads from [`EXPIRE_LABEL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Expiry(u64);

impl Expiry {
    /// The last second RFC 3339 writes, `9999-12-31T23:59:59Z`.
    const LAST: u64 = 253_402_300_799;

    /// The time `seconds` after the Unix epoch. A time past the year 9999 is
    /// held as that year's last second, the latest time RFC 3339 writes.
    pub fn from_unix(seconds: u64) -> Self {
        Self(seconds.min(Self::LAST))
    }

    /// The seconds from the Unix epoch to this time.
    pub fn unix(&self) -> u64 {
        self.0
    }
}

impl Display for Expiry {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        // An expiry holds at most the year 9999's last second, as `from_unix`
        // clamps it. The `i64`, the sum, and the four digits of the year all
        // hold that.
        let seconds = i64::try_from(self.0).unwrap_or_default();
        let time = OffsetDateTime::UNIX_EPOCH + Duration::seconds(seconds);
        write!(
            formatter,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            time.year(),
            u8::from(time.month()),
            time.day(),
            time.hour(),
            time.minute(),
            time.second()
        )
    }
}

/// The text is not a time as [`Expiry`] writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiryError;

impl Display for ExpiryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a lease's end is a time in UTC from 1970 on, written as `2026-12-02T18:07:23Z`",
        )
    }
}

impl Error for ExpiryError {}

impl FromStr for Expiry {
    type Err = ExpiryError;

    /// Reads exactly the form [`Expiry`] writes. An offset other than `Z`, a
    /// fraction of a second, and a date the calendar does not have are
    /// refused.
    fn from_str(text: &str) -> Result<Self, ExpiryError> {
        let time = OffsetDateTime::parse(text, &Rfc3339).map_err(|_| ExpiryError)?;
        let seconds = u64::try_from(time.unix_timestamp()).map_err(|_| ExpiryError)?;
        let expiry = Self::from_unix(seconds);
        // RFC 3339 writes one time many ways, and Pamir writes it one way.
        if expiry.to_string() == text {
            Ok(expiry)
        } else {
            Err(ExpiryError)
        }
    }
}

/// The kind of a lease Pamir made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseKind {
    Start,
    Unpack,
    Upload,
}

impl LeaseKind {
    /// The value [`LEASE_LABEL`] has on a lease of this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Unpack => "unpack",
            Self::Upload => "upload",
        }
    }

    /// The kind after this one, or `None` after the last. [`Lease::read`]
    /// follows it from [`LeaseKind::Start`] through every kind. The match
    /// has an arm for each kind, so a kind added to the enum must be given
    /// its place. A plain list of the kinds could forget one, so this is
    /// kept.
    fn next(self) -> Option<Self> {
        match self {
            Self::Start => Some(Self::Unpack),
            Self::Unpack => Some(Self::Upload),
            Self::Upload => None,
        }
    }
}

/// An error reading a lease that carries [`LEASE_LABEL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// [`LEASE_LABEL`] holds text that is not a kind of lease.
    Kind,
    /// An upload's lease has no [`REPOSITORY_LABEL`], or the label's value
    /// is not a repository's name.
    Repository,
    /// An upload's lease has no [`EXPIRE_LABEL`], or the label's value is
    /// not a time as [`Expiry`] writes it.
    Expiry,
}

impl Display for LeaseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kind => write!(
                formatter,
                "the lease's `{LEASE_LABEL}` label is not a kind of lease"
            ),
            Self::Repository => write!(
                formatter,
                "the upload's lease has no `{REPOSITORY_LABEL}` label with a repository's name"
            ),
            Self::Expiry => write!(
                formatter,
                "the upload's lease has no `{EXPIRE_LABEL}` label with the time it ends"
            ),
        }
    }
}

impl Error for LeaseError {}

/// A lease Pamir made, with what its labels carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lease {
    /// The lease over a start's writable layer, until the layer's container
    /// exists. Each containerd namespace has one, under [`start_lease_id`].
    Start,
    /// The lease over one unpack's snapshots, until the image's config
    /// carries the label for its top snapshot.
    Unpack,
    /// The lease over the blobs pushed to one repository, before a manifest
    /// names them. containerd's collector removes the lease at `expires`.
    Upload {
        repository: Repository,
        expires: Expiry,
    },
}

impl Lease {
    pub fn kind(&self) -> LeaseKind {
        match self {
            Self::Start => LeaseKind::Start,
            Self::Unpack => LeaseKind::Unpack,
            Self::Upload { .. } => LeaseKind::Upload,
        }
    }

    /// The labels that mark the lease, to be written when it is made.
    pub fn labels(&self) -> BTreeMap<String, String> {
        let mut labels =
            BTreeMap::from([(LEASE_LABEL.to_owned(), self.kind().as_str().to_owned())]);
        match self {
            Self::Start | Self::Unpack => {}
            Self::Upload {
                repository,
                expires,
            } => {
                labels.insert(REPOSITORY_LABEL.to_owned(), repository.to_string());
                labels.insert(EXPIRE_LABEL.to_owned(), expires.to_string());
            }
        }
        labels
    }

    /// Reads a lease back from its labels.
    ///
    /// The answer is `None` for a lease without [`LEASE_LABEL`]. Pamir did
    /// not make such a lease, as it did not make a builder's lease. Pamir made
    /// a lease that carries the label, and the answer is an error where its
    /// labels do not read. Labels this module does not write are ignored.
    pub fn read(labels: &BTreeMap<String, String>) -> Option<Result<Self, LeaseError>> {
        let label = labels.get(LEASE_LABEL)?;
        let kind = iter::successors(Some(LeaseKind::Start), |kind| kind.next())
            .find(|kind| kind.as_str() == label);
        Some(match kind {
            None => Err(LeaseError::Kind),
            Some(LeaseKind::Start) => Ok(Self::Start),
            Some(LeaseKind::Unpack) => Ok(Self::Unpack),
            Some(LeaseKind::Upload) => Self::read_upload(labels),
        })
    }

    /// Reads an upload's lease from its labels.
    fn read_upload(labels: &BTreeMap<String, String>) -> Result<Self, LeaseError> {
        let repository = labels
            .get(REPOSITORY_LABEL)
            .and_then(|repository| repository.parse().ok())
            .ok_or(LeaseError::Repository)?;
        let expires = labels
            .get(EXPIRE_LABEL)
            .and_then(|expires| expires.parse().ok())
            .ok_or(LeaseError::Expiry)?;
        Ok(Self::Upload {
            repository,
            expires,
        })
    }
}

/// The text of the containerd filter that lists the leases of one kind.
pub fn filter(kind: LeaseKind) -> String {
    format!("labels.\"{LEASE_LABEL}\"=={}", kind.as_str())
}
