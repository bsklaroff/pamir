//! Watching a directory.
//!
//! A service looks at a whole directory when it starts watching it and when
//! the kernel's queue of events overflowed, and otherwise at the files that
//! changed. A name in an event is a reason to look, and never a fact: the file
//! is there or is gone. A directory is watched before it is first looked at, so
//! a change during the look is an event after it.
//!
//! An overflow is reported for the whole instance and not for a directory,
//! so every directory on that instance is looked at again. A service keeps
//! directories that a pod can write on an instance apart from the one that
//! watches for pamird's sockets.
//!
//! A name is bytes here. The service skips any that it does not look for, the
//! one that a file is written under first among them.

use std::{
    ffi::OsString,
    io,
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::ffi::OsStringExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use tokio::io::{Interest, unix::AsyncFd};

/// One inotify instance, on the loop.
pub struct Watch {
    inotify: AsyncFd<OwnedFd>,
    /// The directories watched, in the order they were added.
    watched: Vec<Watched>,
    /// The directories added and not yet reported, each to be read whole.
    added: Vec<Watched>,
    /// Each directory's path, and the changes it is watched for.
    places: Vec<(Watched, PathBuf, WatchFlags)>,
    buffer: Vec<MaybeUninit<u8>>,
}

/// A directory watched, by the kernel's number for its watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Watched(i32);

/// The changes reported beside a file moved into place and a file removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Also {
    /// No other change.
    Nothing,
    /// A file written in place, such as a log another thread appends to.
    Written,
}

/// A look a service takes at a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Look {
    /// Look at the whole directory: it was just added, or the kernel's queue
    /// overflowed.
    All(Watched),
    /// Look at this name in the directory: it changed, or went.
    Name(Watched, OsString),
    /// The directory itself is gone, and is watched no more.
    Gone(Watched),
}

/// One of the kernel's events, as `fold` reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) watched: Watched,
    pub(crate) flags: ReadFlags,
    pub(crate) name: Option<OsString>,
}

impl Watch {
    /// A new instance. It needs the loop, which waits on its descriptor.
    pub fn new() -> io::Result<Watch> {
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        #[expect(
            unsafe_code,
            reason = "tokio offers a descriptor to wait on only as unsafe, for the sake of one \
                      that is not owned"
        )]
        // SAFETY: the `AsyncFd` owns the descriptor, so it stays open, and is
        // the same descriptor, until the `AsyncFd` is dropped.
        let inotify = unsafe { AsyncFd::register_with_interest(inotify, Interest::READABLE) }?;
        Ok(Watch {
            inotify,
            watched: Vec::new(),
            added: Vec::new(),
            places: Vec::new(),
            // Room for many events of the longest name at once.
            buffer: vec![MaybeUninit::uninit(); 64 * 1024],
        })
    }

    /// Watches a directory. The next `next` reports it as `All`, so that it is
    /// looked at whole once it is watched. A file is reported when it is moved
    /// into place, moved away, or removed. A file written under another name
    /// and renamed into place is reported by both names, and the service
    /// skips the other name. With [`Also::Written`], each
    /// write to the other name is reported too. A directory added again is
    /// watched for the changes the second call asks for.
    pub fn add(&mut self, path: &Path, also: Also) -> io::Result<Watched> {
        let mut flags = WatchFlags::MOVED_TO
            | WatchFlags::MOVED_FROM
            | WatchFlags::DELETE
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR
            | WatchFlags::DONT_FOLLOW;
        if also == Also::Written {
            flags |= WatchFlags::MODIFY;
        }
        let watched = Watched(inotify::add_watch(self.inotify.get_ref(), path, flags)?);
        self.places.retain(|(other, _, _)| *other != watched);
        self.places.push((watched, path.to_owned(), flags));
        if !self.watched.contains(&watched) {
            self.watched.push(watched);
        }
        if !self.added.contains(&watched) {
            self.added.push(watched);
        }
        Ok(watched)
    }

    /// Stops watching a directory. Events already queued for it are not
    /// reported. A directory the kernel stopped watching, as it does for one
    /// that is gone, is no error.
    pub fn remove(&mut self, watched: Watched) -> io::Result<()> {
        self.watched.retain(|other| *other != watched);
        self.added.retain(|other| *other != watched);
        self.places.retain(|(other, _, _)| *other != watched);
        match inotify::remove_watch(self.inotify.get_ref(), watched.0) {
            Ok(()) | Err(Errno::INVAL) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Waits for something to look at. What it gives is never empty.
    pub async fn next(&mut self) -> io::Result<Vec<Look>> {
        if !self.added.is_empty() {
            return Ok(self.added.drain(..).map(Look::All).collect());
        }
        loop {
            let mut ready = self.inotify.readable().await?;
            let events = match ready.try_io(|inotify| read_events(inotify, &mut self.buffer)) {
                Ok(events) => events?,
                Err(_would_block) => continue,
            };
            let mut looks = fold(&events, &self.watched);
            if events
                .iter()
                .any(|event| event.flags.contains(ReadFlags::QUEUE_OVERFLOW))
            {
                self.gone_unseen(&mut looks);
            }
            for look in &looks {
                if let Look::Gone(gone) = look {
                    // A directory moved away is still watched by the kernel
                    // under its new name, until the watch is removed.
                    self.remove(*gone)?;
                }
            }
            if !looks.is_empty() {
                return Ok(looks);
            }
        }
    }
}

impl Watch {
    /// Turns each `All` an overflow gave into `Gone`, for a directory the
    /// kernel no longer watches. The overflow can take with it the events
    /// that said the directory went, and it would otherwise be watched, and
    /// read, for good. The kernel is asked for the directory's watch again:
    /// it gives the same number only while that very directory is watched,
    /// and a directory made again at the path, as a filesystem that reuses
    /// an inode makes it, gets another. A watch made so is removed.
    fn gone_unseen(&self, looks: &mut [Look]) {
        for look in looks.iter_mut() {
            if let Look::All(watched) = look
                && let Some((_, path, flags)) =
                    self.places.iter().find(|(other, _, _)| other == watched)
            {
                match inotify::add_watch(self.inotify.get_ref(), path, *flags) {
                    Ok(number) if number == watched.0 => {}
                    Ok(number) => {
                        let _ = inotify::remove_watch(self.inotify.get_ref(), number);
                        *look = Look::Gone(*watched);
                    }
                    Err(_) => *look = Look::Gone(*watched),
                }
            }
        }
    }
}

/// Reads the events one read of the instance gives, so that a directory
/// changed in a tight loop cannot keep the loop reading. Where the instance
/// held none, the read fails as one that would block, so that the loop waits
/// again.
fn read_events(
    inotify: &AsyncFd<OwnedFd>,
    buffer: &mut [MaybeUninit<u8>],
) -> io::Result<Vec<Event>> {
    let mut reader = inotify::Reader::new(inotify.get_ref(), buffer);
    let mut events = Vec::new();
    loop {
        match reader.next() {
            Ok(event) => events.push(Event {
                watched: Watched(event.wd()),
                flags: event.events(),
                name: event
                    .file_name()
                    .map(|name| OsString::from_vec(name.to_bytes().to_vec())),
            }),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
        if reader.is_buffer_empty() {
            return Ok(events);
        }
    }
}

/// The looks a batch of the kernel's events asks for, among the directories
/// `watched`. An overflow is `All` for every directory, a name is listed
/// once whatever happened to it, and a directory gone is `Gone` and nothing
/// else.
pub(crate) fn fold(events: &[Event], watched: &[Watched]) -> Vec<Look> {
    let gone: Vec<Watched> = watched
        .iter()
        .copied()
        .filter(|directory| {
            events.iter().any(|event| {
                event.watched == *directory
                    && event.flags.intersects(
                        ReadFlags::DELETE_SELF
                            | ReadFlags::MOVE_SELF
                            | ReadFlags::UNMOUNT
                            | ReadFlags::IGNORED,
                    )
            })
        })
        .collect();
    let mut looks = Vec::new();
    if events
        .iter()
        .any(|event| event.flags.contains(ReadFlags::QUEUE_OVERFLOW))
    {
        looks.extend(
            watched
                .iter()
                .filter(|directory| !gone.contains(directory))
                .copied()
                .map(Look::All),
        );
    } else {
        for event in events {
            if let Some(name) = &event.name
                && watched.contains(&event.watched)
                && !gone.contains(&event.watched)
            {
                let look = Look::Name(event.watched, name.clone());
                if !looks.contains(&look) {
                    looks.push(look);
                }
            }
        }
    }
    looks.extend(gone.into_iter().map(Look::Gone));
    looks
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use insta::assert_snapshot;
    use rustix::fs::inotify::ReadFlags;

    use super::{Event, Watched, fold};

    fn event(watched: i32, flags: ReadFlags, name: Option<&str>) -> Event {
        Event {
            watched: Watched(watched),
            flags,
            name: name.map(OsString::from),
        }
    }

    /// One name twice, a name for a directory no longer watched, and a
    /// directory gone; then the same with an overflow among them.
    #[test]
    fn folds_the_events() {
        let watched = [Watched(1), Watched(2), Watched(3)];
        let names = [
            event(1, ReadFlags::MOVED_TO, Some("a.sock")),
            event(2, ReadFlags::DELETE, Some("b.sock")),
            event(1, ReadFlags::MOVED_TO, Some("a.sock")),
            event(9, ReadFlags::MOVED_TO, Some("c.sock")),
            event(3, ReadFlags::DELETE, Some("ingress.sock")),
            event(3, ReadFlags::DELETE_SELF, None),
            event(3, ReadFlags::IGNORED, None),
        ];
        let mut overflowed = names.to_vec();
        overflowed.insert(2, event(-1, ReadFlags::QUEUE_OVERFLOW, None));
        assert_snapshot!(
            format!("{:?}\n{:?}", fold(&names, &watched), fold(&overflowed, &watched)),
            @r#"
        [Name(Watched(1), "a.sock"), Name(Watched(2), "b.sock"), Gone(Watched(3))]
        [All(Watched(1)), All(Watched(2)), Gone(Watched(3))]
        "#
        );
    }
}
