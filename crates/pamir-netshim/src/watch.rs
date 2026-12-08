//! netshim's watch on `/run/pod`, where a program binds a path listener's
//! file. The watch is on before netshim looks at the directory, so a file
//! bound a moment before is not missed. A notice is a reason to look and not
//! a fact: netshim looks at the file a notice names.

use std::{
    io,
    mem::MaybeUninit,
    os::fd::{AsFd, OwnedFd},
    path::Path,
};

use rustix::{
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    task::coop::consume_budget,
};

use crate::{ServeError, Shared};

/// One inotify instance, watching one directory.
#[derive(Debug)]
pub(crate) struct Watch {
    inotify: AsyncFd<OwnedFd>,
}

impl Watch {
    /// Watches `directory` for a file made, moved in, removed, or moved away.
    #[expect(
        unsafe_code,
        reason = "tokio registers a descriptor of no type of its own only by an unsafe call"
    )]
    pub(crate) fn new(directory: &Path) -> io::Result<Watch> {
        let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &inotify,
            directory,
            WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::ONLYDIR,
        )?;
        // SAFETY: the descriptor is an `OwnedFd` moved into the `AsyncFd`,
        // so it stays open, and names the same instance, until the `AsyncFd`
        // is dropped.
        let inotify = unsafe { AsyncFd::register_with_interest(inotify, Interest::READABLE) }
            .map_err(io::Error::from)?;
        Ok(Watch { inotify })
    }

    /// Looks at each path listener a notice names, and at every one where
    /// the kernel's queue of notices overflowed. Returns once the watch has
    /// failed or been taken off.
    pub(crate) async fn run(&self, shared: &Shared) -> ServeError {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        loop {
            let mut ready = match self.inotify.readable().await {
                Ok(ready) => ready,
                Err(error) => return ServeError::Watch(error),
            };
            let mut reader = inotify::Reader::new(self.inotify.get_ref().as_fd(), &mut buffer);
            loop {
                // Each event is a look at a file, and the kernel may hold
                // thousands, so each spends one unit of tokio's budget.
                consume_budget().await;
                let event = match reader.next() {
                    Ok(event) => event,
                    Err(Errno::AGAIN) => {
                        ready.clear_ready();
                        break;
                    }
                    Err(Errno::INTR) => continue,
                    Err(error) => return ServeError::Watch(error.into()),
                };
                let events = event.events();
                // The kernel sends these unasked once the watch is gone.
                if events.intersects(ReadFlags::IGNORED | ReadFlags::UNMOUNT) {
                    return ServeError::WatchLost;
                }
                if events.contains(ReadFlags::QUEUE_OVERFLOW) {
                    shared.look_at_every_listener().await;
                } else if let Some(name) = event.file_name()
                    && let Some(listener) = name.to_bytes().strip_suffix(b".sock")
                    && let Ok(listener) = str::from_utf8(listener)
                {
                    shared.look_at_listener(listener);
                }
            }
        }
    }
}
