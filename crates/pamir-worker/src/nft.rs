//! Running `nft` from pamird's loop. A run takes 4 to 11 ms, and a load of a
//! large table far longer, so the loop never waits on the child: tokio waits
//! for it on a pidfd. The script goes in on the child's standard input, and its
//! output and errors come back on two more pipes, written and read at once so
//! that no pipe fills.
//!
//! pamird drives every run to its end, and so waits for every child it
//! starts, a child killed at its deadline among them. tokio then never
//! installs its handler for `SIGCHLD`. A run dropped before its end would
//! leave its child to tokio, and tokio would install the handler to collect
//! it.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    os::{fd::BorrowedFd, unix::process::ExitStatusExt},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use pamir_netwall::in_namespace;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    join,
    process::{Child, Command},
    time::timeout,
};

/// `nft`, found once on the unit's path when pamird starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nft {
    program: PathBuf,
    deadline: Duration,
}

/// The outcome of a run of `nft`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `nft` succeeded, and printed this.
    Done(String),
    /// `nft` refused the script, in its own words. A refused load commits
    /// nothing, so the table that was in force stays.
    Refused(String),
    /// The run was killed: at its deadline, or by a signal another sent,
    /// such as the kernel's signal when memory runs out. It may have committed
    /// before it was killed, so its outcome is unknown.
    Killed,
    /// The child's pipes or status could not be read after it started, for
    /// the reason this gives. It may have committed, so its outcome is
    /// unknown, as a killed run's outcome is.
    Lost(String),
}

impl Nft {
    /// `nft` at `program`, with `deadline` for each run.
    pub fn new(program: PathBuf, deadline: Duration) -> Nft {
        Nft { program, deadline }
    }

    /// Runs `nft` with `arguments` and `script` on its standard input. With a
    /// `namespace`, the child is started inside it: the loop's thread steps
    /// in, starts the child, and steps back, and the child keeps the
    /// namespace of the thread that made it. The caller drives the future to
    /// its end, so the child is waited for here. A future dropped before its
    /// end kills the child, and leaves its status to tokio.
    pub async fn run(
        &self,
        namespace: Option<BorrowedFd<'_>>,
        arguments: &[&str],
        script: &str,
    ) -> Result<Outcome, NftError> {
        let mut command = Command::new(&self.program);
        command
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = match namespace {
            Some(namespace) => in_namespace(namespace, || command.spawn())
                .map_err(|error| NftError::Join(error.to_string()))?,
            None => command.spawn(),
        };
        let mut child = child.map_err(|error| NftError::Start(error.to_string()))?;
        let outcome = timeout(self.deadline, finish(&mut child, script)).await;
        Ok(match outcome {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(failure)) => {
                let _ended = end(&mut child).await;
                Outcome::Lost(failure)
            }
            Err(_) => match end(&mut child).await {
                Ok(()) => Outcome::Killed,
                Err(failure) => Outcome::Lost(failure),
            },
        })
    }
}

/// Kills the child and waits for it, so its status is collected here and
/// never by a handler for SIGCHLD. A child that has already ended is waited
/// for as it is. A kill that fails, as for a child that ended meanwhile,
/// leaves the wait to collect the child all the same.
async fn end(child: &mut Child) -> Result<(), String> {
    let _killed = child.start_kill();
    child
        .wait()
        .await
        .map(|_| ())
        .map_err(|error| format!("nft could not be waited for: {error}"))
}

/// Feeds the script, reads both outputs to their ends, and waits for the
/// child. A failure says what could not be done.
async fn finish(child: &mut Child, script: &str) -> Result<Outcome, String> {
    let no_pipe = || "nft has no pipe".to_owned();
    let mut input = child.stdin.take().ok_or_else(no_pipe)?;
    let mut output = child.stdout.take().ok_or_else(no_pipe)?;
    let mut errors = child.stderr.take().ok_or_else(no_pipe)?;
    let feed = async {
        let written = input.write_all(script.as_bytes()).await;
        drop(input);
        written
    };
    let mut printed = Vec::new();
    let mut said = Vec::new();
    let (written, read, read_errors) = join!(
        feed,
        output.read_to_end(&mut printed),
        errors.read_to_end(&mut said)
    );
    let pipe = |error: io::Error| format!("nft's pipes could not be written or read: {error}");
    // A child that ends without reading its input closes the pipe first.
    // The run itself has not failed.
    if let Err(error) = written
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(pipe(error));
    }
    read.map_err(pipe)?;
    read_errors.map_err(pipe)?;
    let status = child
        .wait()
        .await
        .map_err(|error| format!("nft could not be waited for: {error}"))?;
    if status.signal().is_some() {
        return Ok(Outcome::Killed);
    }
    if status.success() {
        Ok(Outcome::Done(
            String::from_utf8_lossy(&printed).into_owned(),
        ))
    } else {
        Ok(Outcome::Refused(
            String::from_utf8_lossy(&said).trim().to_owned(),
        ))
    }
}

/// A run of `nft` that never started, so it committed nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NftError {
    /// The child could not be started.
    Start(String),
    /// The thread could not step into the network namespace to start the
    /// child in.
    Join(String),
}

impl Display for NftError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            NftError::Start(error) => write!(formatter, "nft could not be started: {error}"),
            NftError::Join(error) => {
                write!(
                    formatter,
                    "the thread could not step into nft's network namespace: {error}"
                )
            }
        }
    }
}

impl Error for NftError {}
