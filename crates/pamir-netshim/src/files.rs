//! The files netshim makes: sockets a program can rely on once it sees them,
//! and the directories of upstreams.
//!
//! The pod's programs may write `/run/pod`, where they bind their listeners. So
//! netshim binds each of its sockets there in a staging directory of its own.
//! No other user may enter that directory. netshim gives the socket its mode
//! and owner there, and renames it into place in a directory it opens following
//! no link. Neither swapping the socket before its mode is set, nor swapping a
//! directory's path for a link, is a way round a file's owner.

use std::{
    fs, io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, chown},
            net::UnixListener as StdUnixListener,
        },
    },
    path::Path,
};

use rustix::{
    fs::{
        AtFlags, CWD, Dir, FileType, Gid, Mode, OFlags, Stat, Uid, chmod, chmodat, chownat, fchmod,
        fchown, fstat, mkdirat, openat, renameat, statat, unlinkat,
    },
    io::Errno,
    process::{getegid, geteuid},
};
use tokio::net::UnixListener;

/// The first name of each socket netshim binds, before it is renamed into
/// place. It begins with a dot, and no listener's or upstream's file does, so
/// it is netshim's own in any directory. One thread binds one socket at a time,
/// so one name is enough.
pub(crate) const OTHER_NAME: &str = ".netshim.sock";

/// The staging directory in `/run/pod`. Its name begins with a dot, so no
/// listener's or upstream's file has it.
pub(crate) const STAGING: &str = ".netshim";

/// The file of a listener, an upstream, or a pod in an upstream's directory.
pub(crate) fn socket_file(name: &str) -> String {
    format!("{name}.sock")
}

/// Removes the file `name` in `directory`, where there is one.
pub(crate) fn remove_at(directory: &OwnedFd, name: &str) -> io::Result<()> {
    match unlinkat(directory, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Whether `path` is a socket itself, and not a link to one.
pub(crate) fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// The mode of an upstream's directory, from the mode of its files. Each of
/// owner, group, and others that may read or write the files may list and
/// enter the directory, and none may change it: only netshim makes and
/// removes its files. `0600` gives `0500`, and `0660` gives `0550`.
pub(crate) fn directory_mode(file_mode: u16) -> u16 {
    [0o700, 0o070, 0o007]
        .into_iter()
        .filter(|class| file_mode & class & 0o666 != 0)
        .map(|class| class & 0o555)
        .fold(0, |mode, class| mode | class)
}

/// Opens the directory at `path`, following no link at its end.
pub(crate) fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    Ok(openat(
        CWD,
        path,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?)
}

/// Makes the directory `name` in `parent`, or takes the one there, removes
/// every file in it, and gives it `mode` and `owner`. Without
/// `owner` it stays netshim's own. Whatever else is at `name`, a link among
/// them, is removed first. The mode and owner are set through the open
/// directory, so a path swapped meanwhile changes nothing.
///
/// A directory an earlier netshim gave away is first given back to netshim's
/// own user. Changing the mode of a file another user owns would need
/// `CAP_FOWNER`, and changing its owner needs only `CAP_CHOWN`.
pub(crate) fn make_directory(
    parent: &OwnedFd,
    name: &str,
    mode: u16,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {}
        Ok(_) => {
            unlinkat(parent, name, AtFlags::empty())?;
            mkdirat(parent, name, Mode::RWXU)?;
        }
        Err(Errno::NOENT) => mkdirat(parent, name, Mode::RWXU)?,
        Err(error) => return Err(error.into()),
    }
    // The directory is taken by a handle that needs no permission, and every
    // later step goes through that handle. netshim may enter the directory
    // whatever its mode, as root does anyway: its mode is set again below.
    let held = openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let through = format!("/proc/self/fd/{}", held.as_raw_fd());
    chown(&through, Some(geteuid().as_raw()), Some(getegid().as_raw()))?;
    chmod(&through, Mode::RWXU)?;
    let directory = openat(
        CWD,
        &through,
        OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?;
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let file = entry.file_name().to_bytes();
        if file != b"." && file != b".." {
            // An entry that is a directory was made by a program of the pod,
            // and is left.
            let _left = unlinkat(&directory, entry.file_name(), AtFlags::empty());
        }
    }
    fchmod(&directory, Mode::from_raw_mode(u32::from(mode)))?;
    if let Some(owner) = owner {
        let (user, group) = ids(owner)?;
        fchown(&directory, Some(user), Some(group))?;
    }
    Ok(())
}

/// A file as the kernel knows it: its device and its inode. A rename keeps
/// both, and a file made again at the same path has another inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    fn of(stat: &Stat) -> Identity {
        Identity {
            device: stat.st_dev,
            inode: stat.st_ino,
        }
    }
}

/// Binds a socket in the staging directory of `files`, gives it `mode` and
/// then `owner`, and renames it to `file` in `files`, or in its directory
/// `within` where one is given. Returns the listening socket, ready for the
/// loop before the rename so the file is never there unserved, and the file's
/// [`Identity`].
///
/// Each directory is opened for this bind alone, following no link. The
/// staging directory must still be netshim's own with mode `0700`, and the
/// directory `within` must still have `owner`, so a look-alike that a program
/// put in its place is refused. A descriptor held between binds would keep
/// `/run/pod` from being freed, and so from being reported gone. A socket is
/// bound by a path, so the path goes through netshim's own descriptor of the
/// staging directory. No rename can redirect that descriptor.
///
/// The standard library's bind listens with the longest queue the kernel
/// allows.
pub(crate) fn bind_staged(
    files: &Path,
    within: Option<&str>,
    file: &str,
    mode: u16,
    owner: (u32, u32),
) -> io::Result<(UnixListener, Identity)> {
    let (user, group) = ids(owner)?;
    let files = open_directory(files)?;
    let staging = open_staging(&files)?;
    let destination = match within {
        Some(directory) => Some(open_upstream_directory(&files, directory, owner)?),
        None => None,
    };
    remove_at(&staging, OTHER_NAME)?;
    let path = format!("/proc/self/fd/{}/{OTHER_NAME}", staging.as_raw_fd());
    let listener = StdUnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    chmodat(
        &staging,
        OTHER_NAME,
        Mode::from_raw_mode(u32::from(mode)),
        AtFlags::empty(),
    )?;
    chownat(
        &staging,
        OTHER_NAME,
        Some(user),
        Some(group),
        AtFlags::SYMLINK_NOFOLLOW,
    )?;
    let identity = Identity::of(&statat(&staging, OTHER_NAME, AtFlags::SYMLINK_NOFOLLOW)?);
    renameat(
        &staging,
        OTHER_NAME,
        destination.as_ref().unwrap_or(&files),
        file,
    )?;
    Ok((listener, identity))
}

/// Removes the file `file` in `files`, or in its directory `within` where one
/// is given, following no link to the directory. It removes the file only
/// where it is still the one with `identity`. A file bound again at the same
/// path meanwhile is another file, and is left. netshim alone makes and
/// removes these files, on one thread, so nothing changes the path between
/// the look and the removal.
pub(crate) fn remove_staged(
    files: &Path,
    within: Option<&str>,
    file: &str,
    identity: Identity,
) -> io::Result<()> {
    let files = open_directory(files)?;
    let directory = match within {
        Some(directory) => open_within(&files, directory)?,
        None => files,
    };
    match statat(&directory, file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if Identity::of(&stat) == identity => remove_at(&directory, file),
        Ok(_) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Whether the staging directory of `files` is still netshim's own with mode
/// `0700`, as [`bind_staged`] needs it. Nothing is held open after.
pub(crate) fn check_staging(files: &Path) -> io::Result<()> {
    open_staging(&open_directory(files)?).map(drop)
}

/// Whether the upstream's directory `name` in `files` is still there with
/// `owner`, as [`bind_staged`] needs it. Nothing is held open after.
pub(crate) fn check_upstream_directory(
    files: &Path,
    name: &str,
    owner: (u32, u32),
) -> io::Result<()> {
    open_upstream_directory(&open_directory(files)?, name, owner).map(drop)
}

/// Opens the staging directory in `files`, following no link, and refuses it
/// unless it is still netshim's own with mode `0700`.
fn open_staging(files: &OwnedFd) -> io::Result<OwnedFd> {
    let staging = openat(
        files,
        STAGING,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?;
    let stat = fstat(&staging)?;
    if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(io::Error::other(
            "the staging directory is no longer netshim's own",
        ));
    }
    Ok(staging)
}

/// Opens the upstream's directory `name` in `files`, following no link, and
/// refuses it unless it still has `owner`.
fn open_upstream_directory(files: &OwnedFd, name: &str, owner: (u32, u32)) -> io::Result<OwnedFd> {
    let directory = open_within(files, name)?;
    let stat = fstat(&directory)?;
    if stat.st_uid != owner.0 || stat.st_gid != owner.1 {
        return Err(io::Error::other(format!(
            "the directory {name} no longer has the upstream's owner"
        )));
    }
    Ok(directory)
}

/// Opens the directory `name` in `files`, following no link.
fn open_within(files: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    Ok(openat(
        files,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )?)
}

/// An owner and a group as ids. The id that is all ones means "no change" to
/// the kernel, and is refused.
fn ids((user, group): (u32, u32)) -> io::Result<(Uid, Gid)> {
    if user == u32::MAX || group == u32::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an owner or a group of 4294967295",
        ));
    }
    Ok((Uid::from_raw(user), Gid::from_raw(group)))
}
