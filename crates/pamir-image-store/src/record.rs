//! The name of an image record in containerd's image store: a repository and
//! a tag, or a repository and a digest.
//!
//! containerd keys a record by one string and checks only that the string
//! is not empty. A repository holds no `:` and no `@`, so a record's name
//! reads one way. See `docs/reference/internals/image-store.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use sha2::{Digest as _, Sha256, Sha512};

/// A repository's name, as the OCI distribution specification defines it:
/// parts joined by `/`, each part runs of lowercase letters and digits
/// joined by one `.`, one `_`, `__`, or hyphens.
///
/// A host is a part like any other, so `docker.io/library/busybox` is a
/// repository. A host with a port is not, since a repository holds no `:`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Repository(Box<str>);

impl Repository {
    /// The most bytes a repository's name has.
    pub const MAXIMUM_LENGTH: usize = 255;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not a repository's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepositoryError;

impl Display for RepositoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a repository's name has at most {} bytes: parts joined by `/`, each part runs of \
             lowercase letters and digits joined by `.`, `_`, `__` or hyphens",
            Repository::MAXIMUM_LENGTH
        )
    }
}

impl Error for RepositoryError {}

/// The last byte read of a repository's part.
#[derive(Clone, Copy)]
enum Last {
    /// No byte of the part is read yet.
    Start,
    LetterOrDigit,
    Dot,
    Underscore,
    TwoUnderscores,
    Hyphen,
}

/// Returns `true` if `part` is runs of lowercase letters and digits joined
/// by one `.`, one `_`, `__`, or any number of hyphens.
fn is_part(part: &[u8]) -> bool {
    let mut last = Last::Start;
    for byte in part {
        last = match byte {
            b'a'..=b'z' | b'0'..=b'9' => Last::LetterOrDigit,
            b'.' => match last {
                Last::LetterOrDigit => Last::Dot,
                Last::Start
                | Last::Dot
                | Last::Underscore
                | Last::TwoUnderscores
                | Last::Hyphen => return false,
            },
            b'_' => match last {
                Last::LetterOrDigit => Last::Underscore,
                Last::Underscore => Last::TwoUnderscores,
                Last::Start | Last::Dot | Last::TwoUnderscores | Last::Hyphen => return false,
            },
            b'-' => match last {
                Last::LetterOrDigit | Last::Hyphen => Last::Hyphen,
                Last::Start | Last::Dot | Last::Underscore | Last::TwoUnderscores => return false,
            },
            _ => return false,
        };
    }
    match last {
        Last::LetterOrDigit => true,
        Last::Start | Last::Dot | Last::Underscore | Last::TwoUnderscores | Last::Hyphen => false,
    }
}

impl FromStr for Repository {
    type Err = RepositoryError;

    fn from_str(text: &str) -> Result<Self, RepositoryError> {
        if text.len() <= Self::MAXIMUM_LENGTH
            && text.as_bytes().split(|byte| *byte == b'/').all(is_part)
        {
            Ok(Self(text.into()))
        } else {
            Err(RepositoryError)
        }
    }
}

impl Display for Repository {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A tag, as the OCI distribution specification defines it: a letter, a
/// digit, or `_`, and then letters, digits, `.`, `_`, and `-`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tag(Box<str>);

impl Tag {
    /// The most bytes a tag has.
    pub const MAXIMUM_LENGTH: usize = 128;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not a tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagError;

impl Display for TagError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a tag has 1 to {} letters, digits, `.`, `_`, and `-`, and does not begin with `.` \
             or `-`",
            Tag::MAXIMUM_LENGTH
        )
    }
}

impl Error for TagError {}

impl FromStr for Tag {
    type Err = TagError;

    fn from_str(text: &str) -> Result<Self, TagError> {
        let bytes = text.as_bytes();
        let is_tag = (1..=Self::MAXIMUM_LENGTH).contains(&bytes.len())
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            && !bytes.starts_with(b".")
            && !bytes.starts_with(b"-");
        if is_tag {
            Ok(Self(text.into()))
        } else {
            Err(TagError)
        }
    }
}

impl Display for Tag {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The hash that makes a digest.
///
/// containerd reads SHA-384 too (`go-digest`), and Pamir does not: no tool
/// Pamir meets writes it, and OCI's image specification does not name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Algorithm {
    Sha256,
    Sha512,
}

impl Algorithm {
    /// The algorithm's name, the part of a digest before its `:`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }

    /// The count of hexadecimal digits in a digest of this algorithm.
    fn digits(self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Sha512 => 128,
        }
    }

    /// The digest of `bytes` under this algorithm.
    pub fn digest(self, bytes: &[u8]) -> Digest {
        let hash = match self {
            Self::Sha256 => Sha256::digest(bytes).to_vec(),
            Self::Sha512 => Sha512::digest(bytes).to_vec(),
        };
        let hexadecimal: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        Digest(format!("{}:{hexadecimal}", self.name()).into())
    }
}

/// A blob's digest: an algorithm's name, `:`, and the hash as lowercase
/// hexadecimal digits, 64 for SHA-256 and 128 for SHA-512.
///
/// The same bytes have a digest under each algorithm, and containerd keeps
/// a blob under each as two blobs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest(Box<str>);

impl Digest {
    /// The SHA-256 digest of `bytes`. containerd names a blob it makes, and
    /// a layer's uncompressed bytes, by SHA-256.
    pub fn of(bytes: &[u8]) -> Self {
        Algorithm::Sha256.digest(bytes)
    }

    /// The algorithm that made the digest.
    pub fn algorithm(&self) -> Algorithm {
        if self.0.starts_with("sha512:") {
            Algorithm::Sha512
        } else {
            Algorithm::Sha256
        }
    }

    /// The hash's hexadecimal digits, after the algorithm's name.
    pub fn hexadecimal(&self) -> &str {
        self.0
            .split_once(':')
            .map_or(&*self.0, |(_, hexadecimal)| hexadecimal)
    }

    /// Returns `true` if `bytes` have this digest under its algorithm.
    pub fn verifies(&self, bytes: &[u8]) -> bool {
        self.algorithm().digest(bytes) == *self
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not a SHA-256 or SHA-512 digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DigestError;

impl Display for DigestError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a digest is `sha256:` and 64, or `sha512:` and 128, lowercase hexadecimal digits",
        )
    }
}

impl Error for DigestError {}

impl FromStr for Digest {
    type Err = DigestError;

    fn from_str(text: &str) -> Result<Self, DigestError> {
        let is_digest = [Algorithm::Sha256, Algorithm::Sha512]
            .into_iter()
            .any(|algorithm| {
                text.strip_prefix(algorithm.name())
                    .and_then(|rest| rest.strip_prefix(':'))
                    .is_some_and(|hexadecimal| {
                        hexadecimal.len() == algorithm.digits()
                            && hexadecimal
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    })
            });
        if is_digest {
            Ok(Self(text.into()))
        } else {
            Err(DigestError)
        }
    }
}

impl Display for Digest {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The name of an image record that is in a repository.
///
/// A name is written `<repository>:<tag>` or `<repository>@<digest>`, and
/// read back from a record's name. Writing and reading undo each other.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordName {
    Tagged {
        repository: Repository,
        tag: Tag,
    },
    Digested {
        repository: Repository,
        digest: Digest,
    },
}

/// The record's name is neither `<repository>:<tag>` nor
/// `<repository>@<digest>`, so the record is in no repository. A builder or
/// a pull can write such a record: a host with a port, a capital, or a tag
/// and a digest both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordNameError;

impl Display for RecordNameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "the record is in no repository: its name is neither `<repository>:<tag>` nor \
             `<repository>@<digest>`",
        )
    }
}

impl Error for RecordNameError {}

impl FromStr for RecordName {
    type Err = RecordNameError;

    fn from_str(text: &str) -> Result<Self, RecordNameError> {
        if let Some((repository, digest)) = text.split_once('@')
            && let (Ok(repository), Ok(digest)) = (repository.parse(), digest.parse())
        {
            return Ok(Self::Digested { repository, digest });
        }
        if let Some((repository, tag)) = text.rsplit_once(':')
            && let (Ok(repository), Ok(tag)) = (repository.parse(), tag.parse())
        {
            return Ok(Self::Tagged { repository, tag });
        }
        Err(RecordNameError)
    }
}

impl Display for RecordName {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tagged { repository, tag } => write!(formatter, "{repository}:{tag}"),
            Self::Digested { repository, digest } => write!(formatter, "{repository}@{digest}"),
        }
    }
}

/// The text of the containerd filter that finds the image records whose
/// manifest has this digest. A pod names an image by digest, and containerd
/// finds a record by name.
pub fn digest_filter(digest: &Digest) -> String {
    format!("target.digest==\"{digest}\"")
}

/// The decision over a pushed tag, as [`push_tag`] makes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushTag {
    /// The tag has no record, so the push makes one.
    Make,
    /// The tag's record already names the pushed manifest. Nothing is
    /// written.
    Unchanged,
    /// The tag's record names another manifest. A tag never moves, so the
    /// push is refused.
    Refuse,
}

/// Decides what a push of a tag does. `existing` is the digest the tag's
/// record names, or `None` if the tag has no record.
pub fn push_tag(existing: Option<&Digest>, pushed: &Digest) -> PushTag {
    match existing {
        None => PushTag::Make,
        Some(existing) if existing == pushed => PushTag::Unchanged,
        Some(_) => PushTag::Refuse,
    }
}
