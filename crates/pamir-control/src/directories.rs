//! Each namespace's socket directory, `/run/pamir/ns/<namespace>`, which the
//! control role makes from the config, again at each start of pamird.
//!
//! A namespace's socket directory is root's, with the relay's group and the
//! setgid bit, so a socket bound in it, the registry's among them, takes the
//! relay's group. Its mode lets the relay's group list it, and any other user
//! pass through it to a socket that its own mode opens to them. A link at its
//! path is refused and not followed.

use std::{
    collections::BTreeSet,
    error::Error,
    fmt::{self, Display, Formatter},
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    str::FromStr,
};

use pamir_identifiers::Namespace as NamespaceName;
use pamir_records::control::ControlState;
use pamir_service_lifecycle::directories::{DirectoryError, Wanted, make_directories};

/// The places on the host that the control role keeps.
#[derive(Clone, Debug)]
pub struct Places {
    /// The socket the registry dials, `/run/pamir/registry-api.sock`.
    pub registry_socket: PathBuf,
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

/// A namespace's socket directory that the control role could not make or
/// remove.
#[derive(Debug)]
pub enum NamespaceDirectoryError {
    /// A namespace's name is not one a directory takes.
    Name { name: String, reason: String },
    /// The directory could not be removed, or the namespaces' could not be
    /// read.
    Io { path: PathBuf, error: io::Error },
    /// The directory could not be made or corrected.
    Directory(DirectoryError),
}

impl Display for NamespaceDirectoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name { name, reason } => write!(formatter, "`{name}`: {reason}"),
            Self::Io { path, error } => write!(formatter, "`{}`: {error}", path.display()),
            Self::Directory(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for NamespaceDirectoryError {}

/// Makes the socket directory of each namespace the records hold, or
/// corrects its owner and mode, and removes the directory of each namespace
/// they no longer hold, with the sockets in it. One directory that cannot be
/// made stops no other: each is made on its own, and every stale one removed,
/// before the first failure is returned.
pub fn reconcile_namespace_directories(
    places: &Places,
    state: &ControlState,
) -> Result<(), NamespaceDirectoryError> {
    let mut failed = None;
    let mut kept = BTreeSet::new();
    for name in state.namespaces().keys() {
        kept.insert(name.clone());
        let made = NamespaceName::from_str(name)
            .map_err(|error| NamespaceDirectoryError::Name {
                name: name.clone(),
                reason: error.to_string(),
            })
            .and_then(|parsed| {
                let wanted = Wanted {
                    path: places.namespaces.join(parsed.as_str()),
                    user: places.socket_user,
                    group: places.socket_group,
                    mode: SOCKET_DIRECTORY_MODE,
                };
                make_directories(Path::new("/"), &[wanted])
                    .map_err(NamespaceDirectoryError::Directory)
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
                    && NamespaceName::from_str(&name).is_ok()
                    && let Err(error) = fs::remove_dir_all(entry.path())
                {
                    failed.get_or_insert(NamespaceDirectoryError::Io {
                        path: entry.path(),
                        error,
                    });
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            failed.get_or_insert(NamespaceDirectoryError::Io {
                path: places.namespaces.clone(),
                error,
            });
        }
    }
    failed.map_or(Ok(()), Err)
}
