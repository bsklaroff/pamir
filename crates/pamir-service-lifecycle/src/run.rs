//! [`run`], which starts a service in the order the rest needs, runs it on
//! the one event loop, and ends it with a status.

use std::{
    cell::RefCell,
    env,
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    process::{self, ExitCode},
    rc::Rc,
};

use tokio::{
    runtime::{Builder, Runtime},
    task::{LocalSet, spawn_local},
};
use tracing::{debug, error, info, warn};

use crate::{
    Stop,
    job_thread::{self, JobThread, Jobs, Running, STACK_BYTES},
    log::{self, LEVEL_VARIABLE, StandardError},
    memory::{self, Locked, SKIP_VARIABLE},
    panic, stop,
    systemd::{Notifier, watchdog_tick},
};

/// The handle [`run`] gives a service. It holds the loop's connection to
/// systemd, so it stays on the loop's thread:
///
/// ```compile_fail,E0277
/// fn sent<T: Send>() {}
/// sent::<pamir_service_lifecycle::Service>();
/// ```
pub struct Service {
    notifier: Rc<Notifier>,
    stop: Stop,
    threads: Rc<RefCell<Vec<Running>>>,
}

impl Service {
    /// Tells systemd that the service is ready. A unit ordered after this
    /// one starts then, and systemd counts the watchdog from then on.
    pub fn ready(&self) {
        self.notifier.ready();
    }

    /// The request to stop. It resolves at the first `SIGTERM` or `SIGINT`.
    pub fn stop(&self) -> Stop {
        self.stop.clone()
    }

    /// Starts a job thread, named `name` for `top -H`, that runs `body` on the
    /// jobs it is handed. A service starts its threads before it is ready.
    /// Once the service's future returns, [`run`] closes each thread's queue,
    /// and waits for the thread to finish the jobs already in it. A
    /// [`JobThread`] still held anywhere then refuses jobs.
    pub fn start_thread<Job: Send + 'static>(
        &self,
        name: &'static str,
        body: impl FnOnce(Jobs<Job>) + Send + 'static,
    ) -> io::Result<JobThread<Job>> {
        let (thread, running) = job_thread::start(name, body)?;
        self.threads.borrow_mut().push(running);
        Ok(thread)
    }
}

/// Runs a service, and returns the status the process exits with: success
/// where the service's future returned without an error, as it does once
/// asked to stop, and failure for an error. An error is logged once, at
/// `error`.
///
/// Before `main` runs, logging is set up, a panic is made to end the
/// process, the process is kept out of core files and its memory locked,
/// the loop is built, and the words to systemd and the signals to stop are
/// set up, in that order, so that each later step is made under the earlier
/// ones. `main` runs on the loop, inside a local set, so that a service
/// keeps its state on the one thread without a lock.
pub fn run<Main, Failure>(main: impl FnOnce(Service) -> Main) -> ExitCode
where
    Main: Future<Output = Result<(), Failure>>,
    Failure: Error + 'static,
{
    let Ok(writer) = StandardError::open(env::var_os("JOURNAL_STREAM").as_deref()) else {
        // A process with no standard error has nowhere to say why.
        return ExitCode::FAILURE;
    };
    let (filter, refused) = match log::filter(env::var_os(LEVEL_VARIABLE).as_deref()) {
        Ok(filter) => (filter, None),
        Err(error) => (log::default_filter(), Some(error)),
    };
    log::start(writer.clone(), filter);
    panic::set(writer.clone());
    let status = match serve(main, refused, &writer) {
        Ok(Ended::Stopped) => ExitCode::SUCCESS,
        Ok(Ended::Failed) => ExitCode::FAILURE,
        Err(error) => {
            writer.wait_from_now();
            error!("{error}");
            ExitCode::FAILURE
        }
    };
    // The count of lines dropped while the service ran is written before
    // the process exits, waiting for room.
    writer.finish();
    status
}

/// How a service that started ended.
enum Ended {
    /// Its future returned without an error.
    Stopped,
    /// Its future returned an error, which is logged.
    Failed,
}

/// The steps of [`run`] after logging. The first that fails ends the start.
fn serve<Main, Failure>(
    main: impl FnOnce(Service) -> Main,
    refused: Option<log::LogError>,
    writer: &StandardError,
) -> Result<Ended, Box<dyn Error>>
where
    Main: Future<Output = Result<(), Failure>>,
    Failure: Error + 'static,
{
    if let Some(error) = refused {
        return Err(error.into());
    }
    memory::keep_out_of_cores().map_err(StartError::Cores)?;
    match memory::lock(env::var_os(SKIP_VARIABLE).as_deref())? {
        Locked::Taken {
            kilobytes: Some(kilobytes),
        } => info!("memory locked: {kilobytes} kB"),
        Locked::Taken { kilobytes: None } => info!("memory locked"),
        Locked::Skipped => warn!("memory is not locked, as {SKIP_VARIABLE} asks, for a test"),
    }
    let runtime = runtime().map_err(StartError::Loop)?;
    LocalSet::new().block_on(&runtime, async move {
        let notifier = Notifier::connect(env::var_os("NOTIFY_SOCKET").as_deref())?;
        let tick = watchdog_tick(
            env::var_os("WATCHDOG_USEC").as_deref(),
            env::var_os("WATCHDOG_PID").as_deref(),
            process::id(),
        )?;
        let stop = stop::listen().map_err(StartError::Signals)?;
        spawn_local(Rc::clone(&notifier).run(tick, stop.clone()));
        let threads = Rc::new(RefCell::new(Vec::new()));
        let ended = main(Service {
            notifier: Rc::clone(&notifier),
            stop: stop.clone(),
            threads: Rc::clone(&threads),
        })
        .await;
        // A wait stops no work now, so every line waits to be written, the
        // one that says why the service ended among them.
        writer.wait_from_now();
        // An error is logged before anything waits on the threads. Where no
        // stop was asked for, the watchdog then goes unanswered, so that a
        // thread that never ends costs the unit's interval, and a restart,
        // and no more. A stop that was asked for is bounded by the unit's
        // `TimeoutStopSec=` instead.
        let outcome = match ended {
            Ok(()) => Ended::Stopped,
            Err(error) => {
                error!("{error}");
                Ended::Failed
            }
        };
        if !stop.is_requested() {
            debug!(
                "the watchdog goes unanswered while the threads finish, as no stop was asked for"
            );
            notifier.fall_silent();
        }
        notifier.finish(&stop).await;
        // Every thread is ended first, so that they finish together. Each is
        // waited for on the loop, so that a thread that never ends leaves the
        // signals handled, and a second one ends the process. The line before
        // each wait names the thread a stop that hangs is waiting on.
        let ending: Vec<_> = threads
            .take()
            .into_iter()
            .map(|running| {
                drop(running.jobs);
                (running.name, running.ended, running.thread)
            })
            .collect();
        for (name, ended, thread) in ending {
            info!("waiting for the thread `{name}` to finish what it was handed");
            let _ = ended.await;
            // A thread that panicked has aborted the process already.
            let _ = thread.join();
        }
        Ok(outcome)
    })
}

/// The one loop a service runs: tokio's current-thread runtime, with the
/// drivers it needs named. Nothing of Pamir's uses tokio's pool for
/// blocking calls, and `clippy.toml` refuses the calls that reach it. The
/// pool is held to two threads all the same, each with a small stack, since
/// a thread locks its whole stack and glibc keeps an ended thread's stack,
/// still locked, for the next. Two and not one, so that one call that hangs
/// does not hold up every later one.
fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .max_blocking_threads(2)
        .thread_stack_size(STACK_BYTES)
        .thread_name("pamir-blocking")
        .build()
}

/// A step of a service's start that failed.
#[derive(Debug)]
enum StartError {
    Cores(io::Error),
    Loop(io::Error),
    Signals(io::Error),
}

impl Display for StartError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Cores(error) => write!(
                formatter,
                "the service could not mark itself not to be dumped: {error}"
            ),
            StartError::Loop(error) => {
                write!(formatter, "the event loop could not be built: {error}")
            }
            StartError::Signals(error) => write!(
                formatter,
                "the signals to stop could not be caught: {error}"
            ),
        }
    }
}

impl Error for StartError {}
