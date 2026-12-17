//! [`Backoff`], the waits between tries of something that fails again.

use std::time::Duration;

/// The waits between tries of something that failed: the first wait, then
/// twice the wait before, up to the longest. A success starts them again from
/// the first. A cause that repeats is then tried only once in each longest
/// wait, and a failure after a success waits only the first wait.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    first: Duration,
    longest: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(first: Duration, longest: Duration) -> Backoff {
        Backoff {
            first,
            longest,
            next: first,
        }
    }

    /// The wait before the next try, after a failure.
    pub fn failed(&mut self) -> Duration {
        let wait = self.next;
        self.next = self.next.saturating_mul(2).min(self.longest);
        wait
    }

    /// The wait before the next try, after one that went well for `lasted` and
    /// then failed. One that lasted longer than the longest wait was a
    /// success.
    pub fn failed_after(&mut self, lasted: Duration) -> Duration {
        if lasted > self.longest {
            self.next = self.first;
        }
        self.failed()
    }
}
