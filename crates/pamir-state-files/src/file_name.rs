//! A run number, a run of a pod, and the names of the files.
//!
//! A file's name is its kind, then its names, joined by dots, then `.json`.
//! No name holds a dot, so a file's name comes apart one way only, where a
//! `-` between two names would not.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_wire_format::name::{NameError, Namespace, PodName};

/// The ending every file's name has.
const ENDING: &str = ".json";

/// The number of one run of a pod. No two runs on a node share one, not even
/// two under an id whose pod was removed between them, so a run number is
/// taken from a count for the whole node and not for the pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunNumber(u64);

impl RunNumber {
    pub fn new(number: u64) -> Self {
        Self(number)
    }

    pub fn number(self) -> u64 {
        self.0
    }
}

/// The text is not a run number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunNumberError;

impl Display for RunNumberError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a run number is a count in decimal digits, with no 0 ahead of the others, that fits in \
             64 bits",
        )
    }
}

impl Error for RunNumberError {}

impl TryFrom<&[u8]> for RunNumber {
    type Error = RunNumberError;

    fn try_from(bytes: &[u8]) -> Result<Self, RunNumberError> {
        let digits = !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit);
        if !digits || (bytes.starts_with(b"0") && bytes != b"0") {
            return Err(RunNumberError);
        }
        str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse().ok())
            .map(Self)
            .ok_or(RunNumberError)
    }
}

impl FromStr for RunNumber {
    type Err = RunNumberError;

    fn from_str(text: &str) -> Result<Self, RunNumberError> {
        Self::try_from(text.as_bytes())
    }
}

impl Display for RunNumber {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

/// One run of a pod. The run's socket directory, its FIFOs, the directory
/// that receives its output, and its status are each named by it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Run {
    pub namespace: Namespace,
    pub pod: PodName,
    pub number: RunNumber,
}

impl Display for Run {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.namespace, self.pod, self.number)
    }
}

/// A name that no file in its directory has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileNameError {
    /// The name does not end with `.json`.
    Ending,
    /// The name's first part is no kind of file in this directory.
    Kind,
    /// The kind has another number of names after it.
    Count,
    /// A name does not parse.
    Name(NameError),
    /// A run number does not parse.
    RunNumber(RunNumberError),
}

impl Display for FileNameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ending => formatter.write_str("the name does not end with `.json`"),
            Self::Kind => formatter.write_str("the name is of no kind of file in this directory"),
            Self::Count => {
                formatter.write_str("the name has another number of names than its kind has")
            }
            Self::Name(error) => Display::fmt(error, formatter),
            Self::RunNumber(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for FileNameError {}

/// Takes a file's name apart at its dots: its kind, then its names.
pub(crate) fn parts(file_name: &[u8]) -> Result<Vec<&[u8]>, FileNameError> {
    let stem = file_name
        .strip_suffix(ENDING.as_bytes())
        .ok_or(FileNameError::Ending)?;
    Ok(stem.split(|byte| *byte == b'.').collect())
}

/// Joins a kind and its names into a file's name.
pub(crate) fn join(formatter: &mut Formatter<'_>, parts: &[&dyn Display]) -> fmt::Result {
    let mut separator = "";
    for part in parts {
        write!(formatter, "{separator}{part}")?;
        separator = ".";
    }
    formatter.write_str(ENDING)
}

pub(crate) fn namespace(bytes: &[u8]) -> Result<Namespace, FileNameError> {
    Namespace::try_from(bytes).map_err(FileNameError::Name)
}

pub(crate) fn pod(bytes: &[u8]) -> Result<PodName, FileNameError> {
    PodName::try_from(bytes).map_err(FileNameError::Name)
}

pub(crate) fn run_number(bytes: &[u8]) -> Result<RunNumber, FileNameError> {
    RunNumber::try_from(bytes).map_err(FileNameError::RunNumber)
}
