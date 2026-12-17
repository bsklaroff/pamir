//! What the control role keeps on the machine beside its records: the
//! registry's files, worked out from the config, and each namespace's socket
//! directory, `/run/pamir/ns/<namespace>`. Each is written again from the
//! records at pamird's start, so the same records give the same files.
//!
//! A namespace's socket directory is root's, with the relay's group and the
//! setgid bit, so a socket bound in it, the registry's among them, takes the
//! relay's group. Its mode lets the relay's group list it, and any other user
//! pass through it to a socket that its own mode opens to them. A link at its
//! path is refused and not followed.

use std::{
    collections::BTreeSet,
    error::Error,
    ffi::OsStr,
    fmt::{self, Display, Formatter},
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    str::FromStr,
};

use pamir_identifiers::Namespace as NamespaceName;
use pamir_records::{
    control::{ControlState, namespace_name},
    files::{FileError as RecordFileError, registry::namespace_file},
};
use pamir_service_lifecycle::{
    Directory,
    directories::{DirectoryError, Wanted, make_directories},
};
use pamir_state_files::{
    ShapeError, WriteError,
    registry::{self, MachineParts},
};

/// The directories the control role writes in.
#[derive(Clone, Debug)]
pub struct Places {
    /// The registry's directory of state files, `/run/pamir/registry`.
    pub registry: PathBuf,
    /// The directory of the namespaces' socket directories, `/run/pamir/ns`.
    pub namespaces: PathBuf,
    /// The user of each namespace's socket directory, root's on a machine.
    pub socket_user: u32,
    /// The group of each namespace's socket directory, the relay's on a
    /// machine.
    pub socket_group: u32,
}

/// The mode of a namespace's socket directory: setgid, all to its user, a
/// listing to its group, and a way through to anyone.
const SOCKET_DIRECTORY_MODE: u32 = 0o2751;

/// Where containerd keeps its store, which a worker reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Store {
    pub content_directory: String,
    pub snapshots_directory: String,
}

/// A file or directory the control role could not write.
#[derive(Debug)]
pub enum FileError {
    /// A namespace's name is not one a file takes.
    Name { name: String, reason: String },
    /// The records cannot be worked out into the file.
    Record(RecordFileError),
    /// The file's checks refused what the records hold.
    Shape(ShapeError),
    /// The file could not be written as JSON.
    Write(WriteError),
    /// The file could not be written, or the directory made or removed.
    Io { path: PathBuf, error: io::Error },
    /// A namespace's socket directory could not be made or corrected.
    Directory(DirectoryError),
}

impl Display for FileError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            FileError::Name { name, reason } => write!(formatter, "`{name}`: {reason}"),
            FileError::Record(error) => Display::fmt(error, formatter),
            FileError::Shape(error) => Display::fmt(error, formatter),
            FileError::Write(error) => Display::fmt(error, formatter),
            FileError::Io { path, error } => write!(formatter, "`{}`: {error}", path.display()),
            FileError::Directory(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for FileError {}

fn parse_name(name: &str) -> Result<NamespaceName, FileError> {
    NamespaceName::from_str(name).map_err(|error| FileError::Name {
        name: name.to_owned(),
        reason: error.to_string(),
    })
}

/// The registry's machine file, from the store's reserve that the config
/// gives, filled in, and where the worker says containerd keeps its store.
pub fn registry_machine_file(
    reserve_bytes: u64,
    store: &Store,
) -> Result<registry::Machine, FileError> {
    registry::Machine::new(MachineParts {
        reserve_bytes,
        content_directory: PathBuf::from(&store.content_directory),
        snapshots_directory: PathBuf::from(&store.snapshots_directory),
    })
    .map_err(FileError::Shape)
}

/// The mode of the registry's files, which only root reads.
const REGISTRY_FILE_MODE: u32 = 0o600;

/// Replaces a file in the registry's directory whole.
fn write_registry_file(places: &Places, name: &str, bytes: &[u8]) -> Result<(), FileError> {
    Directory::open(&places.registry)
        .and_then(|directory| directory.replace(OsStr::new(name), bytes, REGISTRY_FILE_MODE))
        .map_err(|error| FileError::Io {
            path: places.registry.join(name),
            error,
        })
}

/// Writes each namespace's registry file, and removes the file of each
/// namespace the records no longer hold. One file that cannot be written
/// stops no other: every file is written that can be, and every stale file
/// removed, before the first failure is returned.
pub fn write_registry_namespaces(places: &Places, state: &ControlState) -> Result<(), FileError> {
    let mut failed = None;
    let mut kept = BTreeSet::new();
    for namespace in state.namespaces().values() {
        if let Ok(name) = parse_name(&namespace_name(namespace)) {
            kept.insert(registry::Name::Namespace(name).to_string());
        }
        let written = namespace_file(namespace)
            .map_err(FileError::Record)
            .and_then(|file| {
                let name = registry::Name::Namespace(file.namespace().clone()).to_string();
                write_registry_file(places, &name, &file.write().map_err(FileError::Write)?)
            });
        if let Err(error) = written {
            failed.get_or_insert(error);
        }
    }
    match fs::read_dir(&places.registry) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("namespace.")
                    && name.ends_with(".json")
                    && !kept.contains(&name)
                    && let Err(error) = fs::remove_file(entry.path())
                {
                    failed.get_or_insert(FileError::Io {
                        path: entry.path(),
                        error,
                    });
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            failed.get_or_insert(FileError::Io {
                path: places.registry.clone(),
                error,
            });
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Writes the registry's machine file.
pub fn write_registry_machine(
    places: &Places,
    reserve_bytes: u64,
    store: &Store,
) -> Result<(), FileError> {
    let bytes = registry_machine_file(reserve_bytes, store)?
        .write()
        .map_err(FileError::Write)?;
    write_registry_file(places, &registry::Name::Machine.to_string(), &bytes)
}

/// Makes the socket directory of each namespace the records hold, or
/// corrects its owner and mode, and removes the directory of each namespace
/// they no longer hold, with the sockets in it. One directory that cannot be
/// made stops no other: each is made on its own, and every stale one removed,
/// before the first failure is returned.
pub fn reconcile_namespace_directories(
    places: &Places,
    state: &ControlState,
) -> Result<(), FileError> {
    let mut failed = None;
    let mut kept = BTreeSet::new();
    for name in state.namespaces().keys() {
        kept.insert(name.clone());
        let made = parse_name(name).and_then(|parsed| {
            let wanted = Wanted {
                path: places.namespaces.join(parsed.as_str()),
                user: places.socket_user,
                group: places.socket_group,
                mode: SOCKET_DIRECTORY_MODE,
            };
            make_directories(Path::new("/"), &[wanted]).map_err(FileError::Directory)
        });
        if let Err(error) = made {
            failed.get_or_insert(error);
        }
    }
    match fs::read_dir(&places.namespaces) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !kept.contains(&name)
                    && parse_name(&name).is_ok()
                    && let Err(error) = fs::remove_dir_all(entry.path())
                {
                    failed.get_or_insert(FileError::Io {
                        path: entry.path(),
                        error,
                    });
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            failed.get_or_insert(FileError::Io {
                path: places.namespaces.clone(),
                error,
            });
        }
    }
    failed.map_or(Ok(()), Err)
}
