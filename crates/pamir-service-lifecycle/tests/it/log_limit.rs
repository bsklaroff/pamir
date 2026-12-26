//! The limit on the lines that a peer no one trusts may cause in a log.

use std::{error::Error, fmt::Write, time::Duration};

use insta::assert_snapshot;
use pamir_service_lifecycle::LogLimit;
use tokio::time::advance;

/// The first of a kind is logged at once, and a later one a minute on, with
/// how many came between. Each kind is held to that apart. tokio's clock is
/// paused, and moved by the test.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn logs_each_kind_once_a_minute() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let mut limit = LogLimit::new();
    for (seconds, kind) in [
        (0, "unchecked"),
        (1, "unchecked"),
        (0, "unknown"),
        (58, "unchecked"),
        (1, "unchecked"),
        (0, "unknown"),
        (59, "unchecked"),
        (1, "unchecked"),
    ] {
        advance(Duration::from_secs(seconds)).await;
        writeln!(seen, "{seconds} s later, {kind}: {:?}", limit.log(kind))?;
    }
    assert_snapshot!(seen, @"
    0 s later, unchecked: Some(0)
    1 s later, unchecked: None
    0 s later, unknown: Some(0)
    58 s later, unchecked: None
    1 s later, unchecked: Some(2)
    0 s later, unknown: None
    59 s later, unchecked: None
    1 s later, unchecked: Some(1)
    ");
    Ok(())
}
