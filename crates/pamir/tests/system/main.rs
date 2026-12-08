//! System tests of the services, against a real systemd: the user's own.
//! Each test starts the built `pamir` as a transient unit of the user's
//! manager, which runs a `Type=notify` service with a watchdog as the
//! system's does. A user's systemd cannot lift the limit on locked memory,
//! so the unit runs the service unlocked. `just test-system` runs them.

use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader},
    path::Path,
    process::{self, Command, Stdio},
    thread,
    time::Duration,
};

use insta::assert_snapshot;
use insta_cmd::get_cargo_bin;
use rustix::{
    fs::{CWD, FileType, Mode, mknodat},
    process::{Pid, Signal, kill_process},
};
use tempfile::{TempDir, tempdir};

/// A transient unit of the user's systemd that runs the registry. Each
/// start and each end of the service writes a line into a FIFO the test
/// reads: `started` with the service's process id, and `ended` with how it
/// ended, as systemd tells a unit's commands. Each command opens the FIFO to
/// read as well as to write, so that it never waits for a reader a killed
/// test took away.
struct Unit {
    name: String,
    events: BufReader<File>,
    _directory: TempDir,
}

impl Unit {
    /// Starts the unit, which returns once the service has said it is
    /// ready.
    fn start(test: &str, properties: &[&str]) -> Result<Unit, Box<dyn Error>> {
        let directory = tempdir()?;
        let fifo = directory.path().join("events");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0)?;
        // Held open to write as well as to read, so that it never reads as
        // ended between one command's line and the next.
        let events = BufReader::new(OpenOptions::new().read(true).write(true).open(&fifo)?);
        let name = format!("pamir-test-{test}-{}", process::id());
        let unit = Unit {
            name,
            events,
            _directory: directory,
        };
        let started = Command::new("systemd-run")
            .args(["--user", "--quiet", "--collect"])
            .arg(format!("--unit={}", unit.name))
            .arg("--property=Type=notify")
            // A unit a test leaves, as one ended by the test's timeout does,
            // ends on its own.
            .arg("--property=RuntimeMaxSec=120")
            .arg("--setenv=PAMIR_SKIP_MEMORY_LOCK=1")
            .arg(format!(
                "--property=ExecStartPost=/bin/sh -c 'exec 3<> {}; echo started $$MAINPID >&3'",
                fifo.display()
            ))
            .arg(format!(
                "--property=ExecStopPost=/bin/sh -c 'exec 3<> {}; echo ended $$SERVICE_RESULT \
                 $$EXIT_CODE $$EXIT_STATUS >&3'",
                fifo.display()
            ))
            .args(
                properties
                    .iter()
                    .map(|property| format!("--property={property}")),
            )
            .arg(get_cargo_bin("pamir"))
            .arg("registry")
            .status()?;
        if !started.success() {
            return Err(format!("systemd-run failed: {started}").into());
        }
        Ok(unit)
    }

    /// Waits for the next line a command of the unit writes.
    fn event(&mut self) -> Result<String, Box<dyn Error>> {
        let mut line = String::new();
        self.events.read_line(&mut line)?;
        Ok(line.trim_end().to_owned())
    }

    /// A property systemd shows of the unit.
    fn property(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let output = Command::new("systemctl")
            .args(["--user", "show", "--value"])
            .arg(format!("--property={name}"))
            .arg(&self.name)
            .output()?;
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn systemctl(&self, verb: &str) -> Result<String, Box<dyn Error>> {
        let output = Command::new("systemctl")
            .args(["--user", verb, &self.name])
            .output()?;
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }
}

/// Stops the unit, where a test that failed part way left it running. One
/// that stopped already is gone, and `systemctl` says so to no one.
impl Drop for Unit {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &self.name])
            .stderr(Stdio::null())
            .status();
    }
}

/// The process id in a line that says a service started.
fn started(line: &str) -> Result<Pid, Box<dyn Error>> {
    let pid = line
        .strip_prefix("started ")
        .ok_or("not a start")?
        .parse()?;
    Ok(Pid::from_raw(pid).ok_or("no process id")?)
}

/// systemd counts the registry started only once it says it is ready, and
/// a stop that systemd asks for ends in success.
#[test]
#[ignore = "needs a user session of systemd: `just test-system`"]
fn registry_starts_when_ready_and_stops_when_asked() -> Result<(), Box<dyn Error>> {
    let mut unit = Unit::start("ready-stop", &[])?;
    let first = unit.event()?;
    started(&first)?;
    let state = unit.systemctl("is-active")?;
    unit.systemctl("stop")?;
    let ended = unit.event()?;
    assert_snapshot!(format!("once started: {state}\nonce stopped: {ended}"), @"
    once started: active
    once stopped: ended success exited 0
    ");
    Ok(())
}

/// A registry that stops answering is ended by the watchdog and started
/// again. The test first sees the registry's answers reach systemd, as the
/// time systemd last heard from it moves on. It then freezes the process, so
/// that it answers nothing, as a hung loop answers nothing. It takes over two
/// seconds, since the watchdog waits its whole interval, of two seconds here,
/// before it ends the service.
#[test]
#[ignore = "needs a user session of systemd: `just test-system`"]
fn a_frozen_registry_is_ended_and_started_again() -> Result<(), Box<dyn Error>> {
    let mut unit = Unit::start(
        "frozen",
        &[
            "WatchdogSec=2",
            "TimeoutStopSec=2",
            "Restart=on-watchdog",
            "RestartSec=100ms",
            "LimitCORE=0",
        ],
    )?;
    let first = started(&unit.event()?)?;
    // systemd tells of no answer as it comes, so the test asks until the
    // time moves.
    let heard = unit.property("WatchdogTimestampMonotonic")?;
    while unit.property("WatchdogTimestampMonotonic")? == heard {
        thread::sleep(Duration::from_millis(50));
    }
    kill_process(first, Signal::STOP)?;
    let ended = unit.event()?;
    let second = started(&unit.event()?)?;
    let running = Path::new(&format!("/proc/{}", second.as_raw_nonzero())).exists();
    assert_snapshot!(
        format!(
            "ended: {ended}\nstarted again as another process: {}",
            first != second && running
        ),
        @"
    ended: ended watchdog killed ABRT
    started again as another process: true
    "
    );
    Ok(())
}
