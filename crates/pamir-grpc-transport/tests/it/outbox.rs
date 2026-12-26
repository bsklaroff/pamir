//! The outbox each end of a `Sync` stream sends from.

use std::{error::Error, fmt::Write};

use insta::assert_snapshot;
use pamir_grpc_transport::outbox::{Item, Outbox};
use tonic::Status;

/// What a test queues: a status of something, which coalesces, and a removal
/// of it, which does not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Said {
    Status(&'static str),
    Removed(&'static str),
}

impl Item for Said {
    fn coalesces(&self) -> bool {
        match self {
            Said::Status(_) => true,
            Said::Removed(_) => false,
        }
    }
}

/// A reader that falls behind is sent each thing once, as it then stands: a
/// status already queued is not queued again. A removal keeps its place, and
/// a status queued after it is queued again, so that it is not sent before
/// the removal. A status already taken is queued again. A closed outbox gives
/// what it holds and then nothing, and a failed one gives its failure first.
#[tokio::test(flavor = "current_thread")]
async fn sends_each_thing_once() -> Result<(), Box<dyn Error>> {
    let mut seen = String::new();
    let outbox = Outbox::new();
    for said in [
        Said::Status("a"),
        Said::Status("b"),
        Said::Status("a"),
        Said::Removed("a"),
        Said::Status("a"),
        Said::Status("b"),
        Said::Status("a"),
    ] {
        outbox.push(said);
    }
    outbox.close();
    while let Some(next) = outbox.next().await {
        writeln!(seen, "{:?}", next?)?;
    }
    writeln!(seen, "closed")?;
    let taken = Outbox::new();
    for said in [
        Said::Status("a"),
        Said::Removed("b"),
        Said::Status("a"),
        Said::Status("b"),
    ] {
        taken.push(said);
    }
    // The first `a` taken is not the one queued after the removal, which
    // still says what this one would.
    writeln!(seen, "taken {:?}", taken.next().await)?;
    taken.push(Said::Status("a"));
    for _ in 0..2 {
        writeln!(seen, "taken {:?}", taken.next().await)?;
    }
    taken.push(Said::Status("a"));
    taken.close();
    while let Some(next) = taken.next().await {
        writeln!(seen, "left {:?}", next?)?;
    }
    let failing = Outbox::new();
    failing.push(Said::Status("a"));
    failing.fail(Status::unavailable("a change was not stored"));
    writeln!(
        seen,
        "failed: {:?}",
        failing
            .next()
            .await
            .map(|next| next.map_err(|status| status.message().to_owned()))
    )?;
    assert_snapshot!(seen, @r#"
    Status("a")
    Status("b")
    Removed("a")
    Status("a")
    Status("b")
    closed
    taken Some(Ok(Status("a")))
    taken Some(Ok(Removed("b")))
    taken Some(Ok(Status("a")))
    left Status("b")
    left Status("a")
    failed: Some(Err("a change was not stored"))
    "#);
    Ok(())
}
