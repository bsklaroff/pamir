//! The store's directory and file: the lock on the directory, the checks
//! before redb opens the file, the open at a start, and the rewrite that
//! makes a new file from the live records.
//!
//! Each store has a directory of its own, such as `/var/lib/pamir/control`,
//! which holds the store's file, named for the role, as `control.redb`. The
//! thread takes `flock` on the directory before anything else and holds it
//! until it ends, so a second opener is refused before it touches a file. The
//! directory, unlike the file, is the same for the store's whole life.
//!
//! A store is written under its name with `.new` after it and renamed into
//! place once it is whole, both when a start makes one and when the thread
//! rewrites one. So a file at the store's own name is always one that some
//! pamird finished writing. One that holds nothing, or does not open, is
//! refused and never written over.

use std::{
    error,
    fmt::{self, Display, Formatter},
    fs::File,
    io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use redb::{DatabaseError, Error, StorageError};
use rustix::{
    fs::{
        AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, fchmod, fchown, flock, fstat, fsync,
        mkdir, open as open_path, openat, renameat, statat, unlinkat,
    },
    io::Errno,
    process::{getegid, geteuid},
};
use tracing::{info, warn};

use crate::{
    BoxError, Record, Records, Settings,
    disk::{Failure, Noted, full},
    store::{Meta, Store, check_kinds, check_migrations},
};

/// The mode of a store's directory and of its file. A pod's spec may hold its
/// environment.
const DIRECTORY_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// A store at its open. An open that succeeds leaves the store at the
/// program's newest schema version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    /// The schema version found at the open: how many migrations the store
    /// had, 0 for a store this open made.
    pub found: usize,
}

/// A store that could not be opened. pamird does not start on it, and stops
/// nothing.
#[derive(Debug)]
pub struct OpenError {
    path: PathBuf,
    cause: Cause,
}

/// The reasons a store could not be opened.
#[derive(Debug)]
pub(crate) enum Cause {
    Kind(String),
    NotDirectory(&'static str),
    NotFile(&'static str),
    Empty,
    Damaged(String),
    /// A migration's id holds a line break.
    MigrationId(String),
    /// Another opener holds the store's directory locked.
    Locked,
    /// Another opener holds redb's own lock on the store's file.
    Held,
    NotPamirs,
    OtherRole {
        found: String,
        expected: &'static str,
    },
    Newer {
        found: usize,
        last: String,
        known: usize,
    },
    Diverged {
        number: usize,
        stored: String,
        program: String,
    },
    Migration {
        number: usize,
        id: &'static str,
        reason: BoxError,
    },
    Misplaced {
        kind: &'static str,
        key: String,
        placed: (&'static str, String),
    },
    UnknownKind(String),
    Undecodable {
        kind: &'static str,
        key: String,
        reason: BoxError,
    },
    NoRoom,
    Rewrite(String),
    Ended,
    Io(io::Error),
    Store(Error),
}

impl OpenError {
    pub(crate) fn new(path: &Path, cause: Cause) -> OpenError {
        OpenError {
            path: path.to_owned(),
            cause,
        }
    }
}

impl Display for OpenError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        let directory = self.path.parent().unwrap_or(Path::new("")).display();
        match &self.cause {
            Cause::Kind(kind) => write!(
                formatter,
                "`{path}`'s role names the kind `{kind}`, which the store cannot keep apart: \
                 a kind is not empty, not `meta`, and named once"
            ),
            Cause::NotDirectory(kind) => {
                write!(
                    formatter,
                    "`{directory}` is {kind}, and not a store's directory"
                )
            }
            Cause::NotFile(kind) => write!(formatter, "`{path}` is {kind}, and not a store"),
            Cause::Empty => write!(
                formatter,
                "`{path}` is empty, which no pamird leaves, so it is not taken for a new store"
            ),
            Cause::Damaged(reason) => write!(formatter, "`{path}` is damaged: {reason}"),
            Cause::MigrationId(id) => write!(
                formatter,
                "`{path}`'s role gives the migration id {id:?}, which holds a line break: the \
                 store keeps one migration to a line"
            ),
            Cause::Locked => write!(
                formatter,
                "`{directory}` is locked by another program, such as a second pamird"
            ),
            Cause::Held => write!(
                formatter,
                "`{path}` is held by another program, such as a second pamird"
            ),
            Cause::NotPamirs => write!(
                formatter,
                "`{path}` holds no role's name, so it is not a store of pamird's"
            ),
            Cause::OtherRole { found, expected } => write!(
                formatter,
                "`{path}` is the store of `{found}`, and not of `{expected}`"
            ),
            Cause::Newer { found, last, known } => write!(
                formatter,
                "`{path}` is at schema version {found}, after migration `{last}`, and this \
                 pamird knows {known}"
            ),
            Cause::Diverged {
                number,
                stored,
                program,
            } => write!(
                formatter,
                "`{path}`'s migration {number} is `{stored}`, and this pamird's is `{program}`, \
                 each an id and its schema's hash: another branch's build wrote the store, the \
                 migrations were reordered, or a migration's schema was registered again"
            ),
            Cause::Migration { number, id, reason } => write!(
                formatter,
                "`{path}`'s migration {number} (`{id}`) failed, and the store is as it was: \
                 {reason}"
            ),
            Cause::Misplaced {
                kind,
                key,
                placed: (placed_kind, placed_key),
            } => write!(
                formatter,
                "`{path}` holds under {kind} `{key}` a record whose own place is {placed_kind} \
                 `{placed_key}`"
            ),
            Cause::UnknownKind(kind) => write!(
                formatter,
                "`{path}` holds records of kind `{kind}`, which this pamird does not know"
            ),
            Cause::Undecodable { kind, key, reason } => write!(
                formatter,
                "`{path}`'s {kind} `{key}` does not decode: {reason}"
            ),
            Cause::NoRoom => write!(
                formatter,
                "`{path}` cannot be made, since its disk has no room"
            ),
            Cause::Rewrite(reason) => write!(
                formatter,
                "`{path}` could not be written anew, as every start writes it: {reason}"
            ),
            Cause::Ended => write!(formatter, "`{path}`'s thread ended before it opened it"),
            Cause::Io(error) => write!(formatter, "`{path}` cannot be opened: {error}"),
            Cause::Store(error) => write!(formatter, "`{path}` cannot be opened: {error}"),
        }
    }
}

impl error::Error for OpenError {}

impl From<io::Error> for Cause {
    fn from(error: io::Error) -> Cause {
        Cause::Io(error)
    }
}

impl From<Errno> for Cause {
    fn from(errno: Errno) -> Cause {
        Cause::Io(errno.into())
    }
}

/// redb's errors, by what they say of the file.
impl From<Error> for Cause {
    fn from(error: Error) -> Cause {
        match error {
            Error::DatabaseAlreadyOpen => Cause::Held,
            Error::Corrupted(reason) => Cause::Damaged(reason),
            error => Cause::Store(error),
        }
    }
}

impl From<DatabaseError> for Cause {
    fn from(error: DatabaseError) -> Cause {
        Error::from(error).into()
    }
}

impl From<StorageError> for Cause {
    fn from(error: StorageError) -> Cause {
        Error::from(error).into()
    }
}

/// The name of a role's store file in its directory.
pub(crate) fn file_name(role: &str) -> String {
    format!("{role}.redb")
}

/// A store's directory, locked for as long as this is held, and the store's
/// names in it.
pub(crate) struct Place {
    directory: OwnedFd,
    /// The store file's path, for what is logged and returned.
    pub(crate) path: PathBuf,
    name: String,
    new: String,
}

impl Place {
    /// A cause, as a reason the thread logs and returns.
    pub(crate) fn reason(&self, cause: Cause) -> String {
        OpenError {
            path: self.path.clone(),
            cause,
        }
        .to_string()
    }
}

/// The open's result for the thread: the locked directory, the store, and the
/// first state, read from every record in it.
pub(crate) struct First<R: Records> {
    pub(crate) place: Place,
    pub(crate) store: Store,
    pub(crate) state: R::State,
    /// The number of the last commit.
    pub(crate) commit: u64,
    /// The bytes the records hold.
    pub(crate) live: u64,
    pub(crate) opened: Opened,
    /// Whether the start's rewrite was made. One that met a full disk was
    /// not, and the thread tries it again.
    pub(crate) rewritten: bool,
}

/// Locks the store's directory, then opens the store, or makes it where
/// nothing is there, runs the migrations that are due, reads every record, and
/// rewrites the store.
pub(crate) fn open<R: Records>(settings: &Settings) -> Result<First<R>, OpenError> {
    let name = file_name(R::NAME);
    let path = settings.directory.join(&name);
    let failed = |cause| OpenError {
        path: path.clone(),
        cause,
    };
    check_kinds(<R::Record as Record>::KINDS).map_err(failed)?;
    check_migrations(R::MIGRATIONS).map_err(failed)?;
    let place = Place {
        directory: lock(&settings.directory).map_err(failed)?,
        path: path.clone(),
        new: format!("{name}.new"),
        name,
    };
    remove_what_a_start_left(&place).map_err(failed)?;
    let now = R::MIGRATIONS.len();
    let Some(file) = existing(&place).map_err(failed)? else {
        let meta = Meta::newest::<R>(0);
        let store = rewrite(&place, settings, None, <R::Record as Record>::KINDS, &meta).map_err(
            |failure| {
                failed(match failure {
                    Failure::Full => Cause::NoRoom,
                    Failure::Fault(reason) => Cause::Rewrite(reason),
                })
            },
        )?;
        info!("made `{}` at schema version {now}", path.display());
        return Ok(First {
            place,
            store,
            state: R::State::default(),
            commit: 0,
            live: 0,
            opened: Opened { found: 0 },
            rewritten: true,
        });
    };
    let first = open_existing::<R>(place, settings, file).map_err(failed)?;
    let found = first.opened.found;
    if found == now {
        info!("opened `{}` at schema version {now}", path.display());
    } else {
        info!(
            "migrated `{}` from schema version {found} to {now}",
            path.display()
        );
    }
    Ok(first)
}

/// Opens a store that is there, checks that it is `R`'s, migrates it, reads
/// it, and rewrites it. A rewrite that meets a full disk leaves the store as it
/// is, for the thread to rewrite later.
fn open_existing<R: Records>(
    place: Place,
    settings: &Settings,
    file: OwnedFd,
) -> Result<First<R>, Cause> {
    check(&place.path, &file, FileType::RegularFile, FILE_MODE)?;
    let store = Store::open(File::from(file), Noted::default(), settings)?;
    let meta = store.meta()?.ok_or(Cause::NotPamirs)?;
    if meta.name != R::NAME {
        return Err(Cause::OtherRole {
            found: meta.name,
            expected: R::NAME,
        });
    }
    let found = meta.migrations.len();
    let (meta, state, live) = store.first::<R>(meta)?;
    let (store, rewritten) = match rewrite(
        &place,
        settings,
        Some(&store),
        <R::Record as Record>::KINDS,
        &meta,
    ) {
        // The old store's file has no name now, and the kernel frees it
        // once the store is closed.
        Ok(rewritten) => (rewritten, true),
        Err(Failure::Full) => (store, false),
        Err(Failure::Fault(reason)) => return Err(Cause::Rewrite(reason)),
    };
    Ok(First {
        place,
        store,
        state,
        commit: meta.commit,
        live,
        opened: Opened { found },
        rewritten,
    })
}

/// Writes a new store under `.new`, with every record of `from` where there is
/// one, and renames it into place once it is whole. The new store is open
/// before the rename. A failure before the rename removes what it wrote, and
/// leaves `from` as it was. Once the rename has returned, the path names the
/// new store, so any failure after it is a fault.
pub(crate) fn rewrite(
    place: &Place,
    settings: &Settings,
    from: Option<&Store>,
    kinds: &[&str],
    meta: &Meta,
) -> Result<Store, Failure> {
    let written = write_new(place, settings, from, kinds, meta).and_then(|store| {
        renameat(&place.directory, &place.new, &place.directory, &place.name)
            .map_err(|errno| io_failure(errno.into()))?;
        Ok(store)
    });
    let store = match written {
        Ok(store) => store,
        Err(failure) => {
            let _ = unlinkat(&place.directory, &place.new, AtFlags::empty());
            return Err(failure);
        }
    };
    fsync(&place.directory).map_err(|errno| Failure::Fault(io::Error::from(errno).to_string()))?;
    Ok(store)
}

fn write_new(
    place: &Place,
    settings: &Settings,
    from: Option<&Store>,
    kinds: &[&str],
    meta: &Meta,
) -> Result<Store, Failure> {
    // A rewrite that failed removes what it wrote, but a disk may refuse even
    // the removal, as btrfs can when it is full. The directory is locked, so a
    // file at the name was left by a rewrite.
    match unlinkat(&place.directory, &place.new, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(errno) => return Err(io_failure(errno.into())),
    }
    let file = openat(
        &place.directory,
        &place.new,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(FILE_MODE),
    )
    .map_err(|errno| io_failure(errno.into()))?;
    // The mode a file is made with loses what the umask holds.
    fchmod(&file, Mode::from_raw_mode(FILE_MODE)).map_err(|errno| io_failure(errno.into()))?;
    let noted = Noted::default();
    let store = Store::open(File::from(file), noted.clone(), settings)
        .map_err(|error| noted.failure(error))?;
    store
        .fill(from, kinds, meta)
        .map_err(|error| store.failure(error))?;
    Ok(store)
}

/// An error of the file's own calls, by what the thread does next.
fn io_failure(error: io::Error) -> Failure {
    if full(error.kind()) {
        Failure::Full
    } else {
        Failure::Fault(error.to_string())
    }
}

/// A kind of file, as a refusal names it.
fn described(file_type: FileType) -> &'static str {
    match file_type {
        FileType::RegularFile => "a regular file",
        FileType::Directory => "a directory",
        FileType::Fifo => "a FIFO",
        FileType::Socket => "a socket",
        FileType::CharacterDevice | FileType::BlockDevice => "a device",
        FileType::Symlink => "a symbolic link",
        FileType::Unknown => "an unknown kind of file",
    }
}

/// Makes the store's directory where it is missing, refuses anything else at
/// its path, corrects a wrong owner or mode, and locks it. Its parent is
/// pamird's to make.
fn lock(directory: &Path) -> Result<OwnedFd, Cause> {
    match mkdir(directory, Mode::from_raw_mode(DIRECTORY_MODE)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(errno) => return Err(errno.into()),
    }
    // The entry that names the directory is in its parent, and lasts through
    // a power cut only once the parent is synced, as `pamir install` syncs
    // each directory it makes. It is synced at every start, since a start
    // ended between the two left the entry unsynced for the next.
    let parent = match directory.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fsync(open_path(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)?;
    let opened = match open_path(
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => opened,
        // With `O_DIRECTORY`, a link is refused as not a directory, so what
        // is there is looked at without following it.
        Err(Errno::LOOP | Errno::NOTDIR) => {
            let found = statat(CWD, directory, AtFlags::SYMLINK_NOFOLLOW)?;
            return Err(Cause::NotDirectory(described(FileType::from_raw_mode(
                found.st_mode,
            ))));
        }
        Err(errno) => return Err(errno.into()),
    };
    check(directory, &opened, FileType::Directory, DIRECTORY_MODE)?;
    match flock(&opened, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(opened),
        Err(Errno::WOULDBLOCK) => Err(Cause::Locked),
        Err(errno) => Err(errno.into()),
    }
}

/// Removes what a start or a rewrite that was ended while it wrote a store
/// left. The directory is locked, so no thread is writing it now. A directory
/// there is refused, since pamird makes none.
fn remove_what_a_start_left(place: &Place) -> Result<(), Cause> {
    let left = place.path.with_file_name(&place.new);
    match statat(&place.directory, &place.new, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(found) if FileType::from_raw_mode(found.st_mode) == FileType::Directory => {
            Err(Cause::Io(io::Error::other(format!(
                "`{}` is a directory",
                left.display()
            ))))
        }
        Ok(_) => {
            unlinkat(&place.directory, &place.new, AtFlags::empty())?;
            info!(
                "removed `{}`, left by a pamird that did not finish writing the store",
                left.display()
            );
            Ok(())
        }
        Err(Errno::NOENT) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

/// Opens what is at the store's name for redb, without following a link and
/// without waiting, so that a FIFO there cannot hang the start, or finds
/// nothing there.
fn existing(place: &Place) -> Result<Option<OwnedFd>, Cause> {
    match openat(
        &place.directory,
        &place.name,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => Ok(Some(file)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP) => Err(Cause::NotFile("a symbolic link")),
        Err(Errno::ISDIR) => Err(Cause::NotFile("a directory")),
        Err(Errno::NXIO) => Err(Cause::NotFile("a socket")),
        Err(errno) => Err(errno.into()),
    }
}

/// Refuses a file of the wrong type, or a store file with nothing in it, and
/// corrects a wrong owner or mode, as pamird's start corrects them on a
/// directory.
fn check(path: &Path, opened: &OwnedFd, expected: FileType, mode: u32) -> Result<(), Cause> {
    let found = fstat(opened)?;
    let found_type = FileType::from_raw_mode(found.st_mode);
    if found_type != expected {
        return Err(Cause::NotFile(described(found_type)));
    }
    if expected == FileType::RegularFile && found.st_size == 0 {
        return Err(Cause::Empty);
    }
    let (user, group) = (geteuid(), getegid());
    if (found.st_uid, found.st_gid) != (user.as_raw(), group.as_raw()) {
        fchown(opened, Some(user), Some(group))?;
        warn!(
            "gave `{}` back its owner, {}:{}, in place of {}:{}",
            path.display(),
            user.as_raw(),
            group.as_raw(),
            found.st_uid,
            found.st_gid
        );
    }
    let found_mode = found.st_mode & 0o7777;
    if found_mode != mode {
        fchmod(opened, Mode::from_raw_mode(mode))?;
        warn!(
            "gave `{}` back its mode, {mode:04o}, in place of {found_mode:04o}",
            path.display()
        );
    }
    Ok(())
}

/// Opens the store again after a write met a full disk, since redb answers
/// every call after a failed write with that failure until the store is
/// closed. redb repairs the file as it opens it. The directory stays locked
/// throughout, so no second opener takes the store meanwhile.
pub(crate) fn reopen(store: Store, place: &Place, settings: &Settings) -> Result<Store, String> {
    // The failure the store met is already logged.
    let _ = store.close();
    let file = existing(place)
        .map_err(|cause| place.reason(cause))?
        .ok_or("the store's file is gone")?;
    check(&place.path, &file, FileType::RegularFile, FILE_MODE)
        .map_err(|cause| place.reason(cause))?;
    Store::open(File::from(file), Noted::default(), settings).map_err(|error| error.to_string())
}
