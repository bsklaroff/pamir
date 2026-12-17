//! The waits between tries of something that fails again.

use std::{error::Error, fmt::Write, time::Duration};

use insta::assert_snapshot;
use pamir_service_lifecycle::Backoff;

/// Each wait doubles the one before, up to the longest. A try that went well
/// for longer than that starts them again from the first, and a shorter one
/// does not.
#[test]
fn doubles_each_wait_up_to_the_longest() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    for _ in 0..8 {
        write!(seen, "{} ", backoff.failed().as_secs())?;
    }
    for lasted in [60, 61, 0] {
        let next = backoff.failed_after(Duration::from_secs(lasted));
        write!(seen, "| after {lasted} s well: {} ", next.as_secs())?;
    }
    assert_snapshot!(seen, @"1 2 4 8 16 32 60 60 | after 60 s well: 60 | after 61 s well: 1 | after 0 s well: 2");
    Ok(())
}
