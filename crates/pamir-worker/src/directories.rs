//! The services' runtime directories under `/run/pamir`. pamird makes them as
//! the first act of each start. `/run` is emptied at every boot, and the relay
//! is not root and cannot make its own, so the relay's and the registry's units
//! start after pamird's unit. pamird makes a directory that is missing, and
//! corrects an owner or a mode that is wrong. It never removes a directory or a
//! file in one, so a relay already running keeps its files.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, fchown},
    path::{Path, PathBuf},
};

use pamir_state_files::{
    RELAY_USER,
    paths::{NAMESPACES, REGISTRY, RELAY, RELAY_STATUS},
};
use rustix::fs::{Mode, OFlags, open};

/// A directory's owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// Root.
    Root,
    /// The relay's user, or its group.
    Relay,
}

/// A directory as it should be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wanted {
    path: &'static str,
    user: Owner,
    group: Owner,
    mode: u32,
}

/// The five directories, each after the one that holds it.
const DIRECTORIES: [Wanted; 5] = [
    Wanted {
        path: "/run/pamir",
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o755,
    },
    Wanted {
        path: NAMESPACES,
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o755,
    },
    Wanted {
        path: RELAY,
        user: Owner::Root,
        group: Owner::Relay,
        mode: 0o750,
    },
    Wanted {
        path: REGISTRY,
        user: Owner::Root,
        group: Owner::Root,
        mode: 0o700,
    },
    Wanted {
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

/// The contents of a directory's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// Nothing.
    Missing,
    /// A directory, with its owner and mode.
    Directory {
        /// Its user.
        user: u32,
        /// Its group.
        group: u32,
        /// Its permission bits.
        mode: u32,
    },
    /// Something that is not a directory.
    Other,
}

/// A change a directory needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Makes the directory.
    Make(PathBuf),
    /// Gives the directory its owner.
    Own(PathBuf, u32, u32),
    /// Gives the directory its mode.
    Mode(PathBuf, u32),
}

/// The changes that bring each directory to what it should be, from what
/// each of their paths holds: `/run/pamir`, `/run/pamir/ns`, the relay's
/// directory, the registry's directory, and the directory of the relay's
/// statuses. A path that holds something other than a directory is refused,
/// since pamird never removes a file.
pub fn changes(found: &[Found; 5], ids: Ids) -> Result<Vec<Change>, DirectoryError> {
    let mut changes = Vec::new();
    for (wanted, found) in DIRECTORIES.iter().zip(found) {
        let path = PathBuf::from(wanted.path);
        let id = |owner, root, relay| match owner {
            Owner::Root => root,
            Owner::Relay => relay,
        };
        let user = id(wanted.user, ids.root_user, ids.relay_user);
        let group = id(wanted.group, ids.root_group, ids.relay_group);
        match *found {
            Found::Missing => {
                changes.push(Change::Make(path.clone()));
                changes.push(Change::Own(path.clone(), user, group));
                changes.push(Change::Mode(path, wanted.mode));
            }
            Found::Directory {
                user: found_user,
                group: found_group,
                mode,
            } => {
                if (found_user, found_group) != (user, group) {
                    changes.push(Change::Own(path.clone(), user, group));
                }
                if mode & 0o7777 != wanted.mode {
                    changes.push(Change::Mode(path, wanted.mode));
                }
            }
            Found::Other => return Err(DirectoryError::NotDirectory(path)),
        }
    }
    Ok(changes)
}

/// Makes and corrects the five directories under `root`, the root of the
/// host's files.
pub fn make_directories(root: &Path, ids: Ids) -> Result<(), DirectoryError> {
    let under = |path: &Path| root.join(path.strip_prefix("/").unwrap_or(path));
    let mut found = [Found::Missing; 5];
    for (slot, wanted) in found.iter_mut().zip(DIRECTORIES) {
        let path = under(Path::new(wanted.path));
        *slot = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => Found::Directory {
                user: metadata.uid(),
                group: metadata.gid(),
                mode: metadata.permissions().mode(),
            },
            Ok(_) => Found::Other,
            // A path under a file is no directory either. The file is the one
            // to report, and the path that holds the file reports it.
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || error.kind() == ErrorKind::NotADirectory =>
            {
                Found::Missing
            }
            Err(error) => return Err(DirectoryError::Io(path, error.to_string())),
        };
    }
    for change in changes(&found, ids)? {
        let (path, result) = match change {
            Change::Make(path) => {
                let path = under(&path);
                let made = fs::DirBuilder::new().mode(0o700).create(&path);
                (path, made)
            }
            Change::Own(path, user, group) => {
                let path = under(&path);
                let owned = directory(&path)
                    .and_then(|directory| fchown(&directory, Some(user), Some(group)));
                (path, owned)
            }
            Change::Mode(path, mode) => {
                let path = under(&path);
                let set = directory(&path).and_then(|directory| {
                    directory.set_permissions(fs::Permissions::from_mode(mode))
                });
                (path, set)
            }
        };
        result.map_err(|error: io::Error| DirectoryError::Io(path, error.to_string()))?;
    }
    Ok(())
}

/// Opens the directory at `path`, refusing a link there. Its owner and mode
/// are changed through the open directory, so a link put at the path after
/// it was looked at is never followed.
fn directory(path: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(File::from(open(path, flags, Mode::empty())?))
}

/// A directory that could not be made or corrected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectoryError {
    /// The relay's user or group is missing: install makes it.
    NoUser(&'static str),
    /// A path holds something other than a directory.
    NotDirectory(PathBuf),
    /// A system call failed on a path.
    Io(PathBuf, String),
}

impl Display for DirectoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DirectoryError::NoUser(kind) => write!(
                formatter,
                "the {kind} `{RELAY_USER}` is missing: `pamir install` makes it"
            ),
            DirectoryError::NotDirectory(path) => write!(
                formatter,
                "{} is not a directory, and pamird removes no file",
                path.display()
            ),
            DirectoryError::Io(path, error) => write!(formatter, "{}: {error}", path.display()),
        }
    }
}

impl Error for DirectoryError {}
