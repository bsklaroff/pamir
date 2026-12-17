//! The services' runtime directories under `/run/pamir`. pamird makes them as
//! the first act of each start. `/run` is emptied at every boot, and the relay
//! is not root and cannot make its own, so the relay's and the registry's units
//! start after pamird's unit. pamird makes a directory that is missing, and
//! corrects an owner or a mode that is wrong. It never removes a directory or a
//! file in one, so a relay already running keeps its files.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    path::Path,
};

use pamir_service_lifecycle::directories::{self, Wanted};
pub use pamir_service_lifecycle::directories::{Change, Found};
use pamir_state_files::{
    RELAY_USER,
    paths::{NAMESPACES, REGISTRY, RELAY, RELAY_STATUS},
};

/// A directory's owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// Root.
    Root,
    /// The relay's user, or its group.
    Relay,
}

/// One of the five directories, as it should be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Directory {
    path: &'static str,
    user: Owner,
    group: Owner,
    mode: u32,
}

/// The five directories, each after the one that holds it.
const DIRECTORIES: [Directory; 5] = [
    Directory {
        path: "/run/pamir",
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o755,
    },
    Directory {
        path: NAMESPACES,
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o755,
    },
    Directory {
        path: RELAY,
        user: Owner::Root,
        group: Owner::Relay,
        mode: 0o750,
    },
    Directory {
        path: REGISTRY,
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o700,
    },
    Directory {
        path: RELAY_STATUS,
        user: Owner::Relay,
        group: Owner::Relay,
        mode: 0o750,
    },
];

/// The numbers of the users and groups that own the directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ids {
    /// Root's user, 0 on a machine.
    pub root_user: u32,
    /// Root's group, 0 on a machine.
    pub root_group: u32,
    /// The relay's user.
    pub relay_user: u32,
    /// The relay's group.
    pub relay_group: u32,
}

/// Root's numbers, 0, and the relay's numbers, read from the text of
/// `/etc/passwd` and `/etc/group`. The kernel sets an owner by number, and
/// the relay's number is the one install's user got on this machine.
pub fn ids(passwd: &str, group: &str) -> Result<Ids, DirectoryError> {
    let find = |text: &str, name: &str| {
        text.lines().find_map(|line| {
            let mut fields = line.split(':');
            (fields.next() == Some(name))
                .then(|| fields.nth(1).and_then(|id| id.parse::<u32>().ok()))
                .flatten()
        })
    };
    Ok(Ids {
        root_user: 0,
        root_group: 0,
        relay_user: find(passwd, RELAY_USER).ok_or(DirectoryError::NoUser("user"))?,
        relay_group: find(group, RELAY_USER).ok_or(DirectoryError::NoUser("group"))?,
    })
}

/// The changes that bring each directory to what it should be, from what
/// each of their paths holds: `/run/pamir`, `/run/pamir/ns`, the relay's
/// directory, the registry's directory, and the directory of the relay's
/// statuses. A path that holds something other than a directory is refused,
/// since pamird never removes a file.
pub fn changes(found: &[Found; 5], ids: Ids) -> Result<Vec<Change>, DirectoryError> {
    Ok(directories::changes(&wanted(ids), found)?)
}

/// Makes and corrects the five directories under `root`, the root of the
/// host's files.
pub fn make_directories(root: &Path, ids: Ids) -> Result<(), DirectoryError> {
    Ok(directories::make_directories(root, &wanted(ids))?)
}

/// The five directories as they should be.
fn wanted(ids: Ids) -> Vec<Wanted> {
    let id = |owner, root, relay| match owner {
        Owner::Root => root,
        Owner::Relay => relay,
    };
    DIRECTORIES
        .iter()
        .map(|wanted| Wanted {
            path: wanted.path.into(),
            user: id(wanted.user, ids.root_user, ids.relay_user),
            group: id(wanted.group, ids.root_group, ids.relay_group),
            mode: wanted.mode,
        })
        .collect()
}

/// A directory that could not be made or corrected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectoryError {
    /// The relay's user or group is missing: install makes it.
    NoUser(&'static str),
    /// A directory could not be made or corrected.
    Directory(directories::DirectoryError),
}

impl From<directories::DirectoryError> for DirectoryError {
    fn from(error: directories::DirectoryError) -> DirectoryError {
        DirectoryError::Directory(error)
    }
}

impl Display for DirectoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DirectoryError::NoUser(kind) => write!(
                formatter,
                "the {kind} `{RELAY_USER}` is missing: `pamir install` makes it"
            ),
            DirectoryError::Directory(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for DirectoryError {}
