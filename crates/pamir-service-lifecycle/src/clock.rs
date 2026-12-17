//! [`Clock`], the wall clock a service stamps a record's times by.

use std::time::{Duration, SystemTime};

use tokio::time::Instant;

/// The wall clock a service stamps a record's times by, and sleeps until a
/// time it names by. A service reads the machine's clock at each call, so a
/// correction of the clock, such as a step by NTP after boot, is in the next
/// time it stamps. A test's clock starts at a time the test gives and moves
/// with tokio's clock, so a test that moves tokio's clock moves both.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    /// For a test, the time the clock started at, and when.
    moved: Option<(SystemTime, Instant)>,
}

impl Clock {
    /// The machine's clock.
    pub fn system() -> Clock {
        Clock { moved: None }
    }

    /// A clock for a test, which reads `now` at this moment and then moves
    /// with tokio's clock.
    pub fn new(now: SystemTime) -> Clock {
        Clock {
            moved: Some((now, Instant::now())),
        }
    }

    /// The time now.
    pub fn now(&self) -> SystemTime {
        match self.moved {
            None => SystemTime::now(),
            Some((base, started)) => base + started.elapsed(),
        }
    }

    /// How long until `time`, nothing where it has passed. A sleep for this
    /// long ends by tokio's clock, so a sleep across a step of the machine's
    /// clock ends off by the step.
    pub fn until(&self, time: SystemTime) -> Duration {
        time.duration_since(self.now()).unwrap_or(Duration::ZERO)
    }
}
