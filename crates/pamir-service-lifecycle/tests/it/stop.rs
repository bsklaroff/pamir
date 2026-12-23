use std::{
    convert::Infallible,
    env,
    error::Error,
    io::{self, BufRead, BufReader},
    process::{self, Child, Command, ExitCode, Stdio},
    thread::park,
};

use insta::assert_snapshot;
use pamir_service_lifecycle::{Jobs, Threads, run};
use rustix::process::{Pid, Signal, kill_process};
use tracing::info;

/// Set in the environment of a test run again as a child, which is then a
/// service whose thread never ends. Its value says how the service's future
/// ends: `stop`, once asked to stop, or `fail`, with an error once ready.
const CHILD: &str = "PAMIR_TEST_THREAD_THAT_NEVER_ENDS";

/// Runs the service a child test is, and exits with its status.
fn be_the_service(ending: &str) -> ! {
    let fail = ending == "fail";
    let status = run(|service| async move {
        let _thread = service.start_thread("never-ends", |_jobs: Jobs<Infallible>| {
            loop {
                park();
            }
        })?;
        service.ready();
        info!("ready");
        if fail {
            return Err(io::Error::other("the watched directory is gone"));
        }
        service.stop().requested().await;
        Ok(())
    });
    process::exit(if status == ExitCode::SUCCESS { 0 } else { 1 });
}

/// Runs the named test again as a child service, logging what `filter`
/// lets through. The test runs itself again since the service has to be a
/// process of its own to be sent signals and to exit.
fn start_the_service(test: &str, ending: &str, filter: &str) -> Result<Child, Box<dyn Error>> {
    let mut service = Command::new(env::current_exe()?);
    service
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, ending)
        .env("PAMIR_LOG", filter)
        .env("PAMIR_SKIP_MEMORY_LOCK", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for variable in [
        "NOTIFY_SOCKET",
        "WATCHDOG_USEC",
        "WATCHDOG_PID",
        "JOURNAL_STREAM",
    ] {
        service.env_remove(variable);
    }
    Ok(service.spawn()?)
}

/// Sends the service `SIGINT` once it has logged each of `awaited` in turn,
/// and returns what it logged and how it ended.
fn interrupt_after(mut service: Child, awaited: &[&str]) -> Result<String, Box<dyn Error>> {
    let pid = Pid::from_raw(i32::try_from(service.id())?).ok_or("no process id")?;
    let mut lines = BufReader::new(service.stderr.take().ok_or("no standard error")?);
    let mut printed = String::new();
    for awaited in awaited {
        while !printed.ends_with(awaited) {
            if lines.read_line(&mut printed)? == 0 {
                return Err(format!("the service ended early:\n{printed}").into());
            }
        }
        kill_process(pid, Signal::INT)?;
    }
    while lines.read_line(&mut printed)? > 0 {}
    let status = service.wait()?;
    Ok(format!("exit code: {:?}\n{printed}", status.code()))
}

/// A service whose thread never ends waits for it, once asked to stop, on
/// the loop. So the signals are still handled there, and a second one ends
/// the process at once, with a failing status.
#[test]
fn a_second_signal_ends_a_service_waiting_on_its_thread() -> Result<(), Box<dyn Error>> {
    if let Some(ending) = env::var_os(CHILD) {
        be_the_service(&ending.to_string_lossy());
    }
    let service = start_the_service(
        "stop::a_second_signal_ends_a_service_waiting_on_its_thread",
        "stop",
        "info",
    )?;
    let ended = interrupt_after(service, &["ready\n", "to finish what it was handed\n"])?;
    assert_snapshot!(ended, @"
    exit code: Some(1)
     WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
     INFO it::stop: ready
     INFO pamir_service_lifecycle::stop: stopping, asked by SIGINT
     INFO pamir_service_lifecycle::run: waiting for the thread `never-ends` to finish what it was handed
     WARN pamir_service_lifecycle::stop: stopping at once, asked a second time by SIGINT
    ");
    Ok(())
}

/// A service whose future fails logs the error at once, before it waits for
/// its threads, so that a thread that never ends does not hide why the
/// service ended. It then stops answering the watchdog, as its line at
/// `debug` says, so that a thread that never ends costs the watchdog's
/// interval and no more.
#[test]
fn a_failed_service_says_why_before_it_waits() -> Result<(), Box<dyn Error>> {
    if let Some(ending) = env::var_os(CHILD) {
        be_the_service(&ending.to_string_lossy());
    }
    let service = start_the_service(
        "stop::a_failed_service_says_why_before_it_waits",
        "fail",
        "info,pamir_service_lifecycle::run=debug",
    )?;
    let ended = interrupt_after(
        service,
        &[
            "to finish what it was handed\n",
            "stopping, asked by SIGINT\n",
        ],
    )?;
    assert_snapshot!(ended, @"
    exit code: Some(1)
     WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
     INFO it::stop: ready
    ERROR pamir_service_lifecycle::run: the watched directory is gone
    DEBUG pamir_service_lifecycle::run: the watchdog goes unanswered while the threads finish, as no stop was asked for
     INFO pamir_service_lifecycle::run: waiting for the thread `never-ends` to finish what it was handed
     INFO pamir_service_lifecycle::stop: stopping, asked by SIGINT
     WARN pamir_service_lifecycle::stop: stopping at once, asked a second time by SIGINT
    ");
    Ok(())
}
