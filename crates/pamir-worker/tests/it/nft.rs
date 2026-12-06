use std::{error::Error, fmt::Write, fs, path::PathBuf, time::Duration};

use insta::assert_snapshot;
use pamir_worker::nft::{Nft, Outcome};
use tokio::task::yield_now;

/// Whether this process handles `SIGCHLD`, read from the mask of the
/// signals it catches (`SigCgt`). Signal 17 is bit 16.
fn handles_sigchld() -> Result<bool, Box<dyn Error>> {
    let status = fs::read_to_string("/proc/self/status")?;
    let line = status
        .lines()
        .find(|line| line.starts_with("SigCgt:"))
        .ok_or("no SigCgt")?;
    let mask = u64::from_str_radix(line.trim_start_matches("SigCgt:").trim(), 16)?;
    Ok(mask & (1 << 16) != 0)
}

/// With a stand-in for `nft` named in the test: the script arrives on its
/// input, its output and its errors come back, a failing status is a
/// refusal in its own words, and a deadline of zero kills the child. A child
/// that ends without reading a script too large for the pipe is no failure
/// of the run. A child a signal killed has an unknown outcome, since it may
/// have committed. The child is waited for each time, so the process handles
/// no `SIGCHLD`.
#[tokio::test(flavor = "current_thread")]
async fn runs_a_stand_in_for_nft() -> Result<(), Box<dyn Error>> {
    let echo = Nft::new(PathBuf::from("sh"), Duration::from_secs(10));
    let mut outcomes = String::new();
    writeln!(
        outcomes,
        "{:?}",
        echo.run(None, &["-c", "tr a-z A-Z"], "table inet pamir-host-a\n")
            .await?
    )?;
    writeln!(
        outcomes,
        "{:?}",
        echo.run(
            None,
            &[
                "-c",
                "cat >/dev/null; echo 'Error: No such file or directory' >&2; exit 1"
            ],
            "delete table inet pamir-host-b\n"
        )
        .await?
    )?;
    let large = "x".repeat(1 << 20);
    match echo.run(None, &["-c", "cat"], &large).await? {
        Outcome::Done(printed) => writeln!(outcomes, "a large script: {} bytes", printed.len())?,
        other => writeln!(outcomes, "a large script: {other:?}")?,
    }
    writeln!(
        outcomes,
        "a large script not read: {:?}",
        echo.run(None, &["-c", "exit 0"], &large).await?
    )?;
    let hung = Nft::new(PathBuf::from("sleep"), Duration::ZERO);
    writeln!(outcomes, "{:?}", hung.run(None, &["10"], "").await?)?;
    writeln!(
        outcomes,
        "killed by a signal: {:?}",
        echo.run(None, &["-c", "cat >/dev/null; kill -9 $$"], "")
            .await?
    )?;
    // tokio installs its handler for an orphan when the loop next parks, so
    // the loop parks before the check.
    yield_now().await;
    writeln!(outcomes, "handles SIGCHLD: {}", handles_sigchld()?)?;
    assert_snapshot!(outcomes, @r#"
    Done("TABLE INET PAMIR-HOST-A\n")
    Refused("Error: No such file or directory")
    a large script: 1048576 bytes
    a large script not read: Done("")
    Killed
    killed by a signal: Killed
    handles SIGCHLD: false
    "#);
    Ok(())
}
