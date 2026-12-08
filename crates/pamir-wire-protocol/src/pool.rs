//! The pipes that the connections of netshim or the relay share. A splice
//! between two sockets passes through a pipe, and a connection holds one only
//! while bytes are in it, so an idle connection holds none. The pool keeps one
//! spare and closes any other that comes back, and a pipe that still holds
//! bytes when its connection ends is closed and never returned.
//!
//! A pool belongs to one thread and has no lock. netshim or the relay hands
//! each of its connections a clone of the pool's handle. See
//! `docs/reference/internals/wire-protocol.md`.

use std::{
    cell::{Cell, RefCell},
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    rc::Rc,
};

use rustix::pipe::{PipeFlags, fcntl_getpipe_size, fcntl_setpipe_size, pipe_with};

/// The size the kernel gives a pipe unless it is short of the allowance a user
/// has for pipes.
const USUAL_SIZE: usize = 64 * 1024;

/// How a pool makes and keeps its pipes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolSettings {
    /// The size the pool grows a new pipe to reach. `None` leaves the kernel's
    /// size.
    pub pipe_size: Option<usize>,
    /// Whether the spare is closed when the last connection ends.
    pub close_spare_when_idle: bool,
}

/// The counts a pool keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolCounts {
    /// The connections being carried.
    pub connections: usize,
    /// The pipes lent to connections, each holding bytes.
    pub pipes_holding_bytes: usize,
    /// Whether a spare is kept.
    pub spare: bool,
    /// The pipes made since the pool was made.
    pub pipes_made: u64,
    /// The pipes the kernel gave smaller than its usual size.
    pub pipes_given_small: u64,
}

/// The pipes of the connections of netshim or the relay.
#[derive(Clone, Debug)]
pub struct Pool {
    inner: Rc<Inner>,
}

#[derive(Debug)]
struct Inner {
    settings: PoolSettings,
    spare: RefCell<Option<Pipe>>,
    counts: Cell<PoolCounts>,
}

impl Pool {
    pub fn new(settings: PoolSettings) -> Pool {
        Pool {
            inner: Rc::new(Inner {
                settings,
                spare: RefCell::new(None),
                counts: Cell::new(PoolCounts::default()),
            }),
        }
    }

    pub fn counts(&self) -> PoolCounts {
        let mut counts = self.inner.counts.get();
        counts.spare = self.inner.spare.borrow().is_some();
        counts
    }

    /// Whether the pool keeps a spare. [`Pool::take`] lends a spare without a
    /// call.
    pub(crate) fn has_spare(&self) -> bool {
        self.inner.spare.borrow().is_some()
    }

    /// Lends a pipe: the spare, or a new one.
    pub fn take(&self) -> io::Result<Lease> {
        let spare = self.inner.spare.borrow_mut().take();
        let pipe = match spare {
            Some(pipe) => pipe,
            None => self.make()?,
        };
        self.inner.update(|counts| counts.pipes_holding_bytes += 1);
        Ok(Lease {
            pipe,
            lent: Lent {
                pool: Rc::clone(&self.inner),
            },
        })
    }

    /// Makes a pipe, and grows it where the settings say. A refusal to grow is
    /// no error, and the pipe is used as it is.
    fn make(&self) -> io::Result<Pipe> {
        let (read, write) = pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC)?;
        if let Some(size) = self.inner.settings.pipe_size {
            let _refused = fcntl_setpipe_size(&write, size);
        }
        let size = fcntl_getpipe_size(&write)?;
        self.inner.update(|counts| {
            counts.pipes_made += 1;
            if size < USUAL_SIZE {
                counts.pipes_given_small += 1;
            }
        });
        Ok(Pipe { read, write, size })
    }

    /// Counts a connection as carried until the guard is dropped.
    pub(crate) fn connection(&self) -> ConnectionGuard {
        self.inner.update(|counts| counts.connections += 1);
        ConnectionGuard {
            pool: Rc::clone(&self.inner),
        }
    }
}

impl Inner {
    fn update(&self, change: impl FnOnce(&mut PoolCounts)) {
        let mut counts = self.counts.get();
        change(&mut counts);
        self.counts.set(counts);
    }
}

/// One pipe: its two ends, and how much it holds.
#[derive(Debug)]
pub struct Pipe {
    read: OwnedFd,
    write: OwnedFd,
    size: usize,
}

impl Pipe {
    pub fn read_end(&self) -> BorrowedFd<'_> {
        self.read.as_fd()
    }

    pub fn write_end(&self) -> BorrowedFd<'_> {
        self.write.as_fd()
    }

    /// The most bytes the pipe holds.
    pub fn size(&self) -> usize {
        self.size
    }
}

/// A pipe on loan to a connection. Given back once empty, it may be kept as
/// the spare. Dropped, it still holds bytes, and is closed.
#[derive(Debug)]
pub struct Lease {
    pipe: Pipe,
    lent: Lent,
}

impl Lease {
    pub fn pipe(&self) -> &Pipe {
        &self.pipe
    }

    /// Returns an empty pipe. It is kept as the spare where there is none, and
    /// closed otherwise.
    pub fn give_back(self) {
        let Lease { pipe, lent } = self;
        let mut spare = lent.pool.spare.borrow_mut();
        if spare.is_none() {
            *spare = Some(pipe);
        }
    }
}

/// A pipe counted as lent until this is dropped.
#[derive(Debug)]
struct Lent {
    pool: Rc<Inner>,
}

impl Drop for Lent {
    fn drop(&mut self) {
        self.pool.update(|counts| {
            counts.pipes_holding_bytes = counts.pipes_holding_bytes.saturating_sub(1);
        });
    }
}

/// A connection counted as carried.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    pool: Rc<Inner>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.pool
            .update(|counts| counts.connections = counts.connections.saturating_sub(1));
        if self.pool.counts.get().connections == 0 && self.pool.settings.close_spare_when_idle {
            self.pool.spare.borrow_mut().take();
        }
    }
}
