//! The files pamird writes for the registry under `/run/pamir/registry`: one
//! for each namespace and one for the machine.
//!
//! A namespace's file names no containerd namespace. The registry works that
//! out from the namespace's name, by the rule it shares with pamird in
//! `pamir-image-store`, so no file can name another.

use std::{
    fmt::{self, Display, Formatter},
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use pamir_identifiers as name;
use serde::{Deserialize, Serialize};

use crate::{
    FileNameError, REGISTRY_VERSION, ReadError, ShapeError, WriteError, error::refused, file_name,
    json, set,
};

/// The name of a file in the registry's directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Name {
    /// A namespace's file, `namespace.<namespace>.json`.
    Namespace(name::Namespace),
    /// The machine's file, `machine.json`.
    Machine,
}

impl TryFrom<&[u8]> for Name {
    type Error = FileNameError;

    fn try_from(bytes: &[u8]) -> Result<Self, FileNameError> {
        match file_name::parts(bytes)?.as_slice() {
            [b"namespace", namespace] => Ok(Self::Namespace(file_name::namespace(namespace)?)),
            [b"machine"] => Ok(Self::Machine),
            [b"namespace" | b"machine", ..] => Err(FileNameError::Count),
            _ => Err(FileNameError::Kind),
        }
    }
}

impl FromStr for Name {
    type Err = FileNameError;

    fn from_str(text: &str) -> Result<Self, FileNameError> {
        Self::try_from(text.as_bytes())
    }
}

impl Display for Name {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Namespace(namespace) => file_name::join(formatter, &[&"namespace", namespace]),
            Self::Machine => file_name::join(formatter, &[&"machine"]),
        }
    }
}

/// A public key that may have signed one of the namespace's tokens. The
/// registry defines the key's text and its one algorithm.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    /// The id a token names its key by (`kid`). It holds no control character.
    pub id: String,
    /// The key itself. It may hold newlines, as a PEM key does, and no NUL.
    pub key: String,
}

/// The limits on what a namespace's registry may hold. Each is a number of
/// bytes, and `None` where the namespace's config sets none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Limits {
    /// The most one push may bring.
    pub push_bytes: Option<u64>,
    /// The most one repository may hold, a blob that two hold counting in each.
    pub repository_bytes: Option<u64>,
    /// The most the namespace's repositories may hold together.
    pub namespace_bytes: Option<u64>,
}

/// A namespace's file, `namespace.<namespace>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Namespace {
    namespace: name::Namespace,
    keys: Vec<Key>,
    limits: Limits,
}

impl Namespace {
    /// The most bytes a namespace's file has.
    pub const MAXIMUM_LENGTH: usize = 256 * 1024;

    /// Sorts the keys by id. Fails if two have one id, if an id is empty or
    /// holds a control character, or if a key is empty or holds a NUL. A
    /// namespace with no key has a registry that no token opens.
    pub fn new(
        namespace: name::Namespace,
        mut keys: Vec<Key>,
        limits: Limits,
    ) -> Result<Self, ShapeError> {
        let unfit = |key: &Key| {
            key.id.is_empty()
                || key.id.chars().any(char::is_control)
                || key.key.is_empty()
                || key.key.contains('\0')
        };
        if keys.iter().any(unfit) {
            return Err(ShapeError::Key);
        }
        set::sort(
            &mut keys,
            "keys",
            |first, second| first.id.cmp(&second.id),
            |key| key.id.clone(),
        )?;
        Ok(Self {
            namespace,
            keys,
            limits,
        })
    }

    pub fn namespace(&self) -> &name::Namespace {
        &self.namespace
    }

    pub fn keys(&self) -> &[Key] {
        &self.keys
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    /// Reads the file named for `namespace`. It refuses a file that says it is
    /// for another namespace.
    pub fn read(bytes: &[u8], namespace: &name::Namespace) -> Result<Self, ReadError> {
        json::read(
            bytes,
            REGISTRY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: NamespaceJson| file.into_namespace(namespace),
            Self::json,
        )
    }

    fn json(&self) -> NamespaceJson {
        NamespaceJson {
            version: REGISTRY_VERSION,
            namespace: self.namespace.to_string(),
            keys: self
                .keys
                .iter()
                .map(|key| KeyJson {
                    id: key.id.clone(),
                    key: key.key.clone(),
                })
                .collect(),
            limits: LimitsJson {
                push_bytes: self.limits.push_bytes,
                repository_bytes: self.limits.repository_bytes,
                namespace_bytes: self.limits.namespace_bytes,
            },
        }
    }
}

/// The parts of the machine's file, before [`Machine::new`] checks them. The
/// two directories are named fields so that the code that builds the file
/// cannot give one in the other's place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineParts {
    /// The free space the image store holds back. While less is free the
    /// registry refuses a push.
    pub reserve_bytes: u64,
    /// The directory that holds containerd's content.
    pub content_directory: PathBuf,
    /// The directory that holds containerd's snapshots.
    pub snapshots_directory: PathBuf,
}

/// The machine's file, `machine.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    reserve_bytes: u64,
    content_directory: String,
    snapshots_directory: String,
}

impl Machine {
    /// The most bytes the machine's file has.
    pub const MAXIMUM_LENGTH: usize = 256 * 1024;

    /// The most bytes of a directory's path. Linux's `PATH_MAX` is 4,096 with
    /// the NUL at the end of a path.
    pub const MAXIMUM_PATH_LENGTH: usize = 4095;

    /// Fails if a directory's path is not absolute, holds `..` or a NUL, is
    /// longer than [`Self::MAXIMUM_PATH_LENGTH`], or is not UTF-8.
    pub fn new(parts: MachineParts) -> Result<Self, ShapeError> {
        Ok(Self {
            reserve_bytes: parts.reserve_bytes,
            content_directory: directory("content_directory", parts.content_directory)?,
            snapshots_directory: directory("snapshots_directory", parts.snapshots_directory)?,
        })
    }

    /// The free space the image store holds back. While less is free the
    /// registry refuses a push.
    pub fn reserve_bytes(&self) -> u64 {
        self.reserve_bytes
    }

    /// The directory that holds containerd's content.
    pub fn content_directory(&self) -> &Path {
        Path::new(&self.content_directory)
    }

    /// The directory that holds containerd's snapshots.
    pub fn snapshots_directory(&self) -> &Path {
        Path::new(&self.snapshots_directory)
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    pub fn read(bytes: &[u8]) -> Result<Self, ReadError> {
        json::read(
            bytes,
            REGISTRY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: MachineJson| {
                Self::new(MachineParts {
                    reserve_bytes: file.reserve_bytes,
                    content_directory: PathBuf::from(file.content_directory),
                    snapshots_directory: PathBuf::from(file.snapshots_directory),
                })
                .map_err(refused)
            },
            Self::json,
        )
    }

    fn json(&self) -> MachineJson {
        MachineJson {
            version: REGISTRY_VERSION,
            reserve_bytes: self.reserve_bytes,
            content_directory: self.content_directory.clone(),
            snapshots_directory: self.snapshots_directory.clone(),
        }
    }
}

/// Checks a directory's path, and gives it as the text a file holds.
fn directory(field: &'static str, path: PathBuf) -> Result<String, ShapeError> {
    let no_parent = path.components().all(|component| match component {
        Component::ParentDir => false,
        Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::Normal(_) => {
            true
        }
    });
    let fits = path.is_absolute()
        && no_parent
        && path.as_os_str().len() <= Machine::MAXIMUM_PATH_LENGTH
        && !path.as_os_str().as_encoded_bytes().contains(&0);
    if !fits {
        return Err(ShapeError::Path { field });
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| ShapeError::Path { field })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyJson {
    id: String,
    key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsJson {
    #[serde(deserialize_with = "crate::json::required")]
    push_bytes: Option<u64>,
    #[serde(deserialize_with = "crate::json::required")]
    repository_bytes: Option<u64>,
    #[serde(deserialize_with = "crate::json::required")]
    namespace_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamespaceJson {
    version: u32,
    namespace: String,
    keys: Vec<KeyJson>,
    limits: LimitsJson,
}

impl NamespaceJson {
    fn into_namespace(self, namespace: &name::Namespace) -> Result<Namespace, ReadError> {
        let file_namespace: name::Namespace = json::parse("namespace", &self.namespace)?;
        if &file_namespace != namespace {
            return Err(refused(format!(
                "the file is for namespace {file_namespace}, and its name is for \
                 namespace {namespace}"
            )));
        }
        let keys = self
            .keys
            .into_iter()
            .map(|key| Key {
                id: key.id,
                key: key.key,
            })
            .collect();
        let limits = Limits {
            push_bytes: self.limits.push_bytes,
            repository_bytes: self.limits.repository_bytes,
            namespace_bytes: self.limits.namespace_bytes,
        };
        Namespace::new(file_namespace, keys, limits).map_err(refused)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineJson {
    version: u32,
    reserve_bytes: u64,
    content_directory: String,
    snapshots_directory: String,
}
