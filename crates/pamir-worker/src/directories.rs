//! The services' runtime directories: `/run/pamir`, where pamird binds the
//! sockets its services dial, and `/run/pamir/ns`, the one directory the
//! registry's unit lets it write in. pamird makes them as the first act of each
//! start, since `/run` is emptied at every boot. It makes a directory that is
//! missing, and corrects an owner or a mode that is wrong. It never removes a
//! directory or a file in one.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    path::Path,
};

use pamir_identifiers::RELAY_USER;
pub use pamir_service_lifecycle::directories::{Change, DirectoryError, Found};
use pamir_service_lifecycle::{
    directories::{self, Wanted},
    paths::{NAMESPACES, RUN},
};

/// The mode of each directory: anyone may pass through it to a socket that the
/// socket's own mode opens to them.
const MODE: u32 = 0o755;

/// Who owns what pamird makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ids {
    /// Root's user, 0 on a machine.
    pub root_user: u32,
    /// Root's group, 0 on a machine.
    pub root_group: u32,
    /// The relay's group, which owns the sockets the relay opens.
    pub relay_group: u32,
}

/// The relay's group is missing: install makes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRelayGroup;

impl Display for NoRelayGroup {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the group `{RELAY_USER}` is missing: `pamir install` makes it"
        )
    }
}

impl Error for NoRelayGroup {}

/// Root's numbers, 0, and the relay's group, read from the text of
/// `/etc/group`. The kernel sets an owner by number, and the relay's number is
/// the one install's group got on this machine.
pub fn ids(group: &str) -> Result<Ids, NoRelayGroup> {
    let relay_group = group.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(RELAY_USER))
            .then(|| fields.nth(1).and_then(|id| id.parse().ok()))
            .flatten()
    });
    Ok(Ids {
        root_user: 0,
        root_group: 0,
        relay_group: relay_group.ok_or(NoRelayGroup)?,
    })
}

/// The changes that bring the two directories to what they should be, from
/// what each of their paths holds: `/run/pamir`, and then `/run/pamir/ns`. A
/// path that holds something other than a directory is refused, since pamird
/// never removes a file.
pub fn changes(found: &[Found; 2], ids: Ids) -> Result<Vec<Change>, DirectoryError> {
    directories::changes(&wanted(ids), found)
}

/// Makes and corrects the two directories under `root`, the root of the host's
/// files.
pub fn make_directories(root: &Path, ids: Ids) -> Result<(), DirectoryError> {
    directories::make_directories(root, &wanted(ids))
}

/// The two directories as they should be, each after the one that holds it.
fn wanted(ids: Ids) -> [Wanted; 2] {
    [RUN, NAMESPACES].map(|path| Wanted {
        path: path.into(),
        user: ids.root_user,
        group: ids.root_group,
        mode: MODE,
    })
}
