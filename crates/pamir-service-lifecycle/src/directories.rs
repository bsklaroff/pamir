//! The making of a service's directories. Each is made where it is missing,
//! and its owner and mode corrected where they are wrong, through the open
//! directory, so a link put at its path is never followed. A path that holds
//! something other than a directory is refused, since a service removes no
//! file. pamird makes its runtime directories so at each start, and the
//! control role each namespace's socket directory.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, fchown},
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags, open};

/// A directory as it should be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// Its path on the host.
    pub path: PathBuf,
    /// Its user.
    pub user: u32,
    /// Its group.
    pub group: u32,
    /// Its permission bits, the setgid bit among them where it has it.
    pub mode: u32,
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

/// A directory that could not be made or corrected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectoryError {
    /// A path holds something other than a directory.
    NotDirectory(PathBuf),
    /// A system call failed on a path.
    Io(PathBuf, String),
}

impl Display for DirectoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DirectoryError::NotDirectory(path) => write!(
                formatter,
                "{} is not a directory, and pamird removes no file",
                path.display()
            ),
            DirectoryError::Io(path, error) => write!(
                formatter,
                "the directory {} could not be made or corrected: {error}",
                path.display()
            ),
        }
    }
}

impl Error for DirectoryError {}

/// The changes that bring each wanted directory to what it should be, from
/// what each of their paths holds, in the same order.
pub fn changes(wanted: &[Wanted], found: &[Found]) -> Result<Vec<Change>, DirectoryError> {
    let mut changes = Vec::new();
    for (wanted, found) in wanted.iter().zip(found) {
        let path = wanted.path.clone();
        match *found {
            Found::Missing => {
                changes.push(Change::Make(path.clone()));
                changes.push(Change::Own(path.clone(), wanted.user, wanted.group));
                changes.push(Change::Mode(path, wanted.mode));
            }
            Found::Directory { user, group, mode } => {
                if (user, group) != (wanted.user, wanted.group) {
                    changes.push(Change::Own(path.clone(), wanted.user, wanted.group));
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

/// What `path` holds, without following a link there.
fn look(path: &Path) -> Result<Found, DirectoryError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(Found::Directory {
            user: metadata.uid(),
            group: metadata.gid(),
            mode: metadata.permissions().mode(),
        }),
        Ok(_) => Ok(Found::Other),
        // A path under a file is no directory either. The file is the one to
        // report, and the path that holds the file reports it.
        Err(error)
            if error.kind() == ErrorKind::NotFound || error.kind() == ErrorKind::NotADirectory =>
        {
            Ok(Found::Missing)
        }
        Err(error) => Err(DirectoryError::Io(path.to_owned(), error.to_string())),
    }
}

/// Makes each directory, in order, or corrects it, under `root`, the root of
/// the host's files. An error names the path on the host.
pub fn make_directories(root: &Path, wanted: &[Wanted]) -> Result<(), DirectoryError> {
    let under = |path: &Path| root.join(path.strip_prefix("/").unwrap_or(path));
    let found = wanted
        .iter()
        .map(|wanted| {
            look(&under(&wanted.path)).map_err(|error| match error {
                DirectoryError::Io(_, error) => DirectoryError::Io(wanted.path.clone(), error),
                DirectoryError::NotDirectory(_) => {
                    DirectoryError::NotDirectory(wanted.path.clone())
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for change in changes(wanted, &found)? {
        let (path, result) = match change {
            Change::Make(path) => {
                let made = fs::DirBuilder::new().mode(0o700).create(under(&path));
                (path, made)
            }
            Change::Own(path, user, group) => {
                let owned = directory(&under(&path))
                    .and_then(|directory| fchown(&directory, Some(user), Some(group)));
                (path, owned)
            }
            Change::Mode(path, mode) => {
                let set = directory(&under(&path)).and_then(|directory| {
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
