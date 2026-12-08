//! A connection carried both ways between two sockets, with `splice` through
//! a pipe from the pool, and never through the carrier's memory.
//!
//! How a connection ends depends on what ended it:
//!
//! - An end of file from one side closes the other side for writing, and the
//!   other direction carries on.
//! - A write that fails ends its own direction alone: the far end that would
//!   take no more may still have a reply on its way.
//! - A read that fails ends the whole connection at once: its far end is
//!   gone, and nothing more can come from it.
//! - A receiver that takes nothing for [`HALF_CLOSED_DEADLINE`] after its
//!   sender closed ends the whole connection, since it would otherwise keep
//!   the pipe for good. A connection with both ends open is never timed.
//!
//! A `splice` into a socket whose peer has gone raises `SIGPIPE`, since
//! `splice` cannot ask for `MSG_NOSIGNAL` as `send` does. So netshim and the
//! relay leave `SIGPIPE` ignored, as Rust's runtime sets it before `main`.
//!
//! A TCP sender's urgent byte, sent with `MSG_OOB`, is dropped, as a plain
//! read drops it, and the bytes after it are carried. `splice` stops at the
//! urgent mark, so the direction steps past it with one read through memory.
//!
//! [`step`] decides what a direction does next. It is a plain function of
//! what the direction's last call said. See
//! `docs/reference/internals/wire-protocol.md`.

use std::{os::fd::BorrowedFd, pin::pin, time::Duration};

use rustix::{
    io::{Errno, write},
    net::{RecvFlags, Shutdown, recv, shutdown},
    pipe::{SpliceFlags, splice},
};
use tokio::{
    io::Interest,
    select,
    task::yield_now,
    time::{Instant, sleep_until},
};

use crate::{
    pool::{Lease, Pool},
    socket::{Stream, hung_up, wait},
};

/// How long a receiver may take nothing once its sender has closed.
pub const HALF_CLOSED_DEADLINE: Duration = Duration::from_secs(60);

/// The most bytes read through memory to step past an urgent mark: one page,
/// the smallest a pipe can be.
const PAST_URGENT_MARK: usize = 4096;

/// The bytes a direction writes without waiting before it lets other tasks
/// run once. A direction waits only when a call would block. Under gVisor,
/// where each call is costly, a busy connection may never block, and would
/// otherwise hold the one thread of netshim or the relay.
pub const PAUSE_AFTER: usize = 8 * 1024 * 1024;

/// The outcome of the last call on a direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
    /// The sender has nothing to read yet.
    NothingToRead,
    /// Some of the sender's bytes are in a pipe.
    Read,
    /// The sender is at its end.
    EndOfFile,
    ReadFailed,
    /// The receiver took bytes, and this many are left in the pipe.
    Wrote {
        left: usize,
    },
    /// The receiver takes no more for now.
    ReceiverFull,
    WriteFailed,
    /// The sender hung up while bytes wait for the receiver.
    SenderHungUp,
    DeadlinePassed,
}

/// The next thing a direction does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Reads the sender into a pipe.
    Read,
    /// Waits for something new from the sender, then reads it.
    WaitForSender,
    /// Writes what the pipe holds to the receiver.
    Write,
    /// Waits for the receiver to take more, for the sender to hang up, and
    /// for the deadline.
    WaitForReceiver,
    /// Ends the direction, and closes the receiver for writing.
    Shut,
    /// Ends the direction alone, its pipe closed with what it holds.
    EndAlone,
    /// Ends the whole connection, in this way.
    EndConnection(End),
}

/// The next thing a direction does, and the deadline it then has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub next: Next,
    pub deadline: Option<Instant>,
}

/// Decides what a direction does after its last call said `said`. A
/// direction has a deadline only while it holds bytes its receiver will not
/// take and its sender has hung up: the deadline is set at the hang-up, and
/// set again each time the receiver takes bytes.
pub fn step(said: Said, deadline: Option<Instant>, now: Instant) -> Step {
    let (next, deadline) = match said {
        Said::NothingToRead => (Next::WaitForSender, None),
        Said::Read => (Next::Write, None),
        Said::EndOfFile => (Next::Shut, None),
        Said::ReadFailed => (Next::EndConnection(End::ReadFailed), None),
        Said::DeadlinePassed => (Next::EndConnection(End::ReceiverStalled), None),
        Said::Wrote { left: 0 } => (Next::Read, None),
        Said::Wrote { .. } => (Next::Write, deadline.map(|_| now + HALF_CLOSED_DEADLINE)),
        Said::ReceiverFull => (Next::WaitForReceiver, deadline),
        Said::WriteFailed => (Next::EndAlone, None),
        Said::SenderHungUp => (
            Next::WaitForReceiver,
            deadline.or(Some(now + HALF_CLOSED_DEADLINE)),
        ),
    };
    Step { next, deadline }
}

/// How a connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Both directions ended, each at an end of file or a failed write.
    Finished,
    /// A read failed: the far end is gone.
    ReadFailed,
    /// A receiver took nothing for [`HALF_CLOSED_DEADLINE`] after its sender
    /// closed.
    ReceiverStalled,
}

/// How a connection ended, and the bytes it carried each way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    pub how: End,
    pub near_to_far: u64,
    pub far_to_near: u64,
}

/// One connection between two sockets: `near`, the side that opened it, and
/// `far`.
#[derive(Debug)]
pub struct Connection<Near, Far> {
    near: Near,
    far: Far,
    outward: Direction,
    inward: Direction,
}

impl<Near: Stream, Far: Stream> Connection<Near, Far> {
    pub fn new(near: Near, far: Far) -> Self {
        Connection {
            near,
            far,
            outward: Direction::default(),
            inward: Direction::default(),
        }
    }

    /// Moves bytes both ways until the connection has ended, then closes both
    /// sockets. A socket closed with bytes unread resets its peer. That reset
    /// is how an ending reaches the next hop. `pool` is a handle on the one
    /// pool of netshim or the relay.
    pub async fn carry(mut self, pool: Pool) -> Ended {
        let _counted = pool.connection();
        let how = {
            let mut outward = pin!(self.outward.run(&self.near, &self.far, &pool));
            let mut inward = pin!(self.inward.run(&self.far, &self.near, &pool));
            let (mut outward_done, mut inward_done) = (false, false);
            loop {
                let ended = select! {
                    ended = &mut outward, if !outward_done => {
                        outward_done = true;
                        ended
                    }
                    ended = &mut inward, if !inward_done => {
                        inward_done = true;
                        ended
                    }
                };
                if let Some(how) = ended {
                    break how;
                }
                if outward_done && inward_done {
                    break End::Finished;
                }
            }
        };
        Ended {
            how,
            near_to_far: self.outward.carried,
            far_to_near: self.inward.carried,
        }
    }
}

/// One direction of a connection: the bytes it holds in a pipe, its
/// deadline, what it has carried, and what it has written since it last
/// waited.
#[derive(Debug, Default)]
struct Direction {
    held: Option<Held>,
    deadline: Option<Instant>,
    carried: u64,
    unwaited: usize,
}

/// A pipe on loan, and the bytes left in it.
#[derive(Debug)]
struct Held {
    lease: Lease,
    left: usize,
}

impl Direction {
    /// Carries from `sender` to `receiver` until the direction ends. Returns
    /// how the connection ends where the direction ends all of it, and `None`
    /// where it ends alone.
    async fn run(
        &mut self,
        sender: &impl Stream,
        receiver: &impl Stream,
        pool: &Pool,
    ) -> Option<End> {
        let mut next = Next::Read;
        loop {
            let said = match next {
                Next::Read => {
                    self.pause_if_due().await;
                    self.read(sender, pool)
                }
                Next::WaitForSender => {
                    self.unwaited = 0;
                    match wait(sender, Interest::READABLE).await {
                        Ok(_) => self.read(sender, pool),
                        Err(_) => Said::ReadFailed,
                    }
                }
                Next::Write => {
                    self.pause_if_due().await;
                    self.write(receiver)
                }
                Next::WaitForReceiver => {
                    self.unwaited = 0;
                    self.wait_for_receiver(sender, receiver).await
                }
                Next::Shut => {
                    let _already_gone = shutdown(receiver, Shutdown::Write);
                    return None;
                }
                Next::EndAlone => {
                    self.held = None;
                    return None;
                }
                Next::EndConnection(how) => return Some(how),
            };
            let Step {
                next: then,
                deadline,
            } = step(said, self.deadline, Instant::now());
            self.deadline = deadline;
            next = then;
        }
    }

    /// Lets other tasks run once where the direction has written
    /// [`PAUSE_AFTER`] bytes since it last waited. It comes before a call, and
    /// never between a call that would block and its wait.
    async fn pause_if_due(&mut self) {
        if self.unwaited >= PAUSE_AFTER {
            self.unwaited = 0;
            yield_now().await;
        }
    }

    /// Reads what the sender has into a pipe.
    fn read(&mut self, sender: &impl Stream, pool: &Pool) -> Said {
        // A new pipe costs several calls. Where the pool keeps no spare, the
        // sender is looked at first, so a connection that has sent nothing
        // makes no pipe.
        if !pool.has_spare() {
            let mut byte = [0];
            loop {
                match recv(sender, &mut byte, RecvFlags::PEEK | RecvFlags::DONTWAIT) {
                    Ok((0, _)) => return Said::EndOfFile,
                    Ok(_) => break,
                    Err(Errno::INTR) => {}
                    Err(Errno::AGAIN) => return Said::NothingToRead,
                    Err(_) => return Said::ReadFailed,
                }
            }
        }
        // A pipe the pool cannot make, as when netshim or the relay is out of
        // descriptors, ends the connection. It is reported as a read that
        // failed, since nothing yet reads how a connection ended more finely.
        let Ok(lease) = pool.take() else {
            return Said::ReadFailed;
        };
        let pipe = lease.pipe();
        let spliced = loop {
            let flags = SpliceFlags::MOVE | SpliceFlags::NONBLOCK;
            match splice(sender, None, pipe.write_end(), None, pipe.size(), flags) {
                Err(Errno::INTR) => {}
                spliced => break spliced,
            }
        };
        let said = match spliced {
            Ok(0) => Said::EndOfFile,
            Ok(count) => {
                self.held = Some(Held { lease, left: count });
                return Said::Read;
            }
            Err(Errno::AGAIN) => Said::NothingToRead,
            Err(_) => Said::ReadFailed,
        };
        // A TCP sender's `splice` stops at an urgent byte, and never steps
        // over it. It says that nothing waits, or that the stream has ended
        // once the sender closes, though bytes wait behind the mark.
        let stalled = match said {
            Said::EndOfFile | Said::NothingToRead => sender.may_hold_urgent_data(),
            Said::Read
            | Said::ReadFailed
            | Said::Wrote { .. }
            | Said::ReceiverFull
            | Said::WriteFailed
            | Said::SenderHungUp
            | Said::DeadlinePassed => false,
        };
        if stalled {
            match past_urgent_mark(sender, pipe.write_end()) {
                Ok(0) => {}
                Ok(count) => {
                    self.held = Some(Held { lease, left: count });
                    return Said::Read;
                }
                // The pipe may hold some of the bytes, so it is closed with
                // the lease, and never given back.
                Err(()) => return Said::ReadFailed,
            }
        }
        lease.give_back();
        said
    }

    /// Writes what the pipe holds to the receiver.
    fn write(&mut self, receiver: &impl Stream) -> Said {
        let Some(held) = self.held.as_mut() else {
            return Said::Wrote { left: 0 };
        };
        let pipe = held.lease.pipe();
        loop {
            let flags = SpliceFlags::MOVE | SpliceFlags::NONBLOCK;
            match splice(pipe.read_end(), None, receiver, None, held.left, flags) {
                Ok(0) | Err(Errno::AGAIN) => return Said::ReceiverFull,
                Ok(count) => {
                    held.left = held.left.saturating_sub(count);
                    self.carried += u64::try_from(count).unwrap_or(u64::MAX);
                    self.unwaited = self.unwaited.saturating_add(count);
                    let left = held.left;
                    if left == 0
                        && let Some(Held { lease, .. }) = self.held.take()
                    {
                        lease.give_back();
                    }
                    return Said::Wrote { left };
                }
                Err(Errno::INTR) => {}
                Err(_) => return Said::WriteFailed,
            }
        }
    }

    /// Waits for the receiver to take more, and meanwhile for the sender to
    /// hang up and for the deadline.
    async fn wait_for_receiver(&mut self, sender: &impl Stream, receiver: &impl Stream) -> Said {
        let deadline = self.deadline;
        select! {
            biased;
            writable = wait(receiver, Interest::WRITABLE) => match writable {
                Ok(_) => self.write(receiver),
                Err(_) => Said::WriteFailed,
            },
            () = hung_up(sender), if deadline.is_none() => Said::SenderHungUp,
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                Said::DeadlinePassed
            }
        }
    }
}

/// Steps a TCP `sender` past an urgent mark where bytes wait behind it, and
/// puts those bytes in the empty pipe whose write end is `pipe`. Returns how
/// many it put there: 0 where no bytes wait, as at an end of file.
///
/// A plain `recv` drops the urgent byte, as any reader that does not ask for
/// it drops it, and reads past the mark. Once past it, `splice` goes on. These
/// few bytes alone pass through memory. They fit a pipe's smallest size, so
/// one write puts them all in the empty pipe.
fn past_urgent_mark(sender: &impl Stream, pipe: BorrowedFd<'_>) -> Result<usize, ()> {
    let mut byte = [0];
    loop {
        match recv(sender, &mut byte, RecvFlags::PEEK | RecvFlags::DONTWAIT) {
            Ok((0, _)) | Err(Errno::AGAIN) => return Ok(0),
            Ok(_) => break,
            Err(Errno::INTR) => {}
            Err(_) => return Err(()),
        }
    }
    let mut bytes = [0; PAST_URGENT_MARK];
    let count = loop {
        match recv(sender, &mut bytes, RecvFlags::DONTWAIT) {
            Ok((count, _)) => break count,
            Err(Errno::AGAIN) => return Ok(0),
            Err(Errno::INTR) => {}
            Err(_) => return Err(()),
        }
    };
    let read = bytes.get(..count).ok_or(())?;
    match write(pipe, read) {
        Ok(written) if written == count => Ok(count),
        Ok(_) | Err(_) => Err(()),
    }
}
