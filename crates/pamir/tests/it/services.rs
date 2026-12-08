//! The three services as programs: ready, the watchdog, a stop, the lines
//! they log, and the starts they refuse. A service started here runs with
//! its memory unlocked, as `PAMIR_SKIP_MEMORY_LOCK` asks, since only root can
//! raise the limit on locked memory.

use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader, Read},
    os::{
        fd::OwnedFd,
        unix::{
            fs::MetadataExt,
            net::{UnixDatagram, UnixStream},
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use insta::{assert_snapshot, with_settings};
use insta_cmd::{assert_cmd_snapshot, get_cargo_bin};
use rustix::{
    fs::fstat,
    process::{Pid, Signal, getuid, kill_process},
};
use tempfile::{TempDir, tempdir};

/// A command with the variables taken away that a test's own environment
/// could hold, which tell a service of a systemd, a journal, a filter, or a
/// lock.
fn clean(mut command: Command) -> Command {
    for variable in [
        "NOTIFY_SOCKET",
        "WATCHDOG_USEC",
        "WATCHDOG_PID",
        "JOURNAL_STREAM",
        "PAMIR_LOG",
        "PAMIR_SKIP_MEMORY_LOCK",
    ] {
        command.env_remove(variable);
    }
    command
}

/// A socket in a temporary directory that stands in for systemd's: the test
/// reads each word a service sends.
struct Systemd {
    directory: TempDir,
    socket: UnixDatagram,
}

impl Systemd {
    fn new() -> Result<Systemd, Box<dyn Error>> {
        let directory = tempdir()?;
        let socket = UnixDatagram::bind(directory.path().join("notify"))?;
        Ok(Systemd { directory, socket })
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("notify")
    }

    /// Waits for the next word.
    fn word(&self) -> Result<String, Box<dyn Error>> {
        let mut buffer = [0; 256];
        let length = self.socket.recv(&mut buffer)?;
        Ok(String::from_utf8(buffer[..length].to_vec())?)
    }
}

/// A service a test started. It is killed when the test ends, however the
/// test ends, so that a test that fails partway leaves no process behind.
struct Started(Child);

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Asks a service to stop, as systemd does.
fn terminate(service: &Started) -> Result<(), Box<dyn Error>> {
    let pid = Pid::from_raw(i32::try_from(service.0.id())?).ok_or("no process id")?;
    kill_process(pid, Signal::TERM)?;
    Ok(())
}

/// How a service ended, and what it printed on its standard error, in the
/// form `assert_cmd_snapshot!` gives a command that ends by itself. The tests
/// that use it send the service a signal while it runs, which
/// `assert_cmd_snapshot!`, running the command to its end, cannot.
fn ended(mut service: Started) -> Result<String, Box<dyn Error>> {
    let mut stderr = String::new();
    if let Some(mut pipe) = service.0.stderr.take() {
        pipe.read_to_string(&mut stderr)?;
    }
    let status = service.0.wait()?;
    Ok(format!(
        "success: {}\nexit_code: {}\n----- stderr -----\n{stderr}",
        status.success(),
        status
            .code()
            .map_or("none".to_owned(), |code| code.to_string()),
    ))
}

/// Every signal a process catches, read from `SigCgt`, where signal n is bit
/// n - 1.
fn caught(service: &Started) -> Result<String, Box<dyn Error>> {
    let status = fs::read_to_string(format!("/proc/{}/status", service.0.id()))?;
    let line = status
        .lines()
        .find(|line| line.starts_with("SigCgt:"))
        .ok_or("no SigCgt")?;
    let mask = u64::from_str_radix(line.trim_start_matches("SigCgt:").trim(), 16)?;
    let names = [
        (1, "SIGHUP"),
        (2, "SIGINT"),
        (7, "SIGBUS"),
        (11, "SIGSEGV"),
        (15, "SIGTERM"),
        (17, "SIGCHLD"),
    ];
    Ok((1..=64)
        .filter(|number| mask & (1 << (number - 1)) != 0)
        .map(|number| {
            names
                .iter()
                .find(|(known, _)| *known == number)
                .map_or(number.to_string(), |(_, name)| (*name).to_owned())
        })
        .collect::<Vec<_>>()
        .join(", "))
}

/// The registry says it is ready, and then answers the watchdog at half the
/// interval systemd gives it. Of the signals a service could be sent, it
/// catches the two to stop and no other, `SIGCHLD` and `SIGHUP` among them.
/// Rust's own start catches `SIGBUS` and `SIGSEGV`, to report a thread's
/// stack overflowing. Its memory under `/proc` is root's, since it has
/// marked itself not to be dumped, and not the user's who started it. A test
/// run as root cannot tell the two apart, and does not check. Asked to stop,
/// it says so to systemd and in its log, and ends in success.
#[test]
fn registry_reports_ready_and_stops_when_asked() -> Result<(), Box<dyn Error>> {
    let systemd = Systemd::new()?;
    let mut registry = clean(Command::new(get_cargo_bin("pamir")));
    let registry = Started(
        registry
            .arg("registry")
            .env("NOTIFY_SOCKET", systemd.path())
            .env("WATCHDOG_USEC", "200000")
            .env("PAMIR_SKIP_MEMORY_LOCK", "1")
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let mut before = Vec::new();
    while before.iter().filter(|word| *word == "WATCHDOG=1").count() < 2 {
        before.push(systemd.word()?);
    }
    let caught = caught(&registry)?;
    let owner = fs::metadata(format!("/proc/{}/mem", registry.0.id()))?.uid();
    // The owner is root of the process's user namespace, or the overflow
    // user where that namespace maps no root: in either case not the test's
    // own user, unless the test is root.
    if !getuid().is_root() {
        assert_ne!(
            owner,
            getuid().as_raw(),
            "the registry's memory is the test's user's, so it can be dumped"
        );
    }
    terminate(&registry)?;
    // A tick of the watchdog may come between the signal and the stop.
    let stopping = loop {
        let word = systemd.word()?;
        if word != "WATCHDOG=1" {
            break word;
        }
    };
    let ended = ended(registry)?;
    with_settings!({filters => vec![(r#"version="[^"]*""#, r#"version="[version]""#)]}, {
        assert_snapshot!(format!(
            "words: {}, then {stopping}\ncaught: {caught}\n{ended}",
            before.join(", "),
        ), @r#"
        words: READY=1, WATCHDOG=1, WATCHDOG=1, then STOPPING=1
        caught: SIGINT, SIGBUS, SIGSEGV, SIGTERM
        success: true
        exit_code: 0
        ----- stderr -----
         WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
         INFO pamir_registry: started version="[version]"
         INFO pamir_registry: ready
         INFO pamir_service_lifecycle::stop: stopping, asked by SIGTERM
        "#);
    });
    Ok(())
}

/// pamird reaches the same code as the registry, so that it is wired is all
/// this shows.
#[test]
fn daemon_reports_ready() -> Result<(), Box<dyn Error>> {
    let systemd = Systemd::new()?;
    let mut daemon = clean(Command::new(get_cargo_bin("pamir")));
    let daemon = Started(
        daemon
            .arg("daemon")
            .env("NOTIFY_SOCKET", systemd.path())
            .env("PAMIR_SKIP_MEMORY_LOCK", "1")
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let word = systemd.word()?;
    terminate(&daemon)?;
    let ended = ended(daemon)?;
    with_settings!({filters => vec![(r#"version="[^"]*""#, r#"version="[version]""#)]}, {
        assert_snapshot!(format!("{word}\n{ended}"), @r#"
        READY=1
        success: true
        exit_code: 0
        ----- stderr -----
         WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
         INFO pamird: started version="[version]"
         INFO pamird: ready
         INFO pamir_service_lifecycle::stop: stopping, asked by SIGTERM
        "#);
    });
    Ok(())
}

/// The relay reaches the same code as the registry, so that it is wired is
/// all this shows.
#[test]
fn relay_reports_ready() -> Result<(), Box<dyn Error>> {
    let systemd = Systemd::new()?;
    let mut relay = clean(Command::new(get_cargo_bin("pamir")));
    let relay = Started(
        relay
            .arg("relay")
            .env("NOTIFY_SOCKET", systemd.path())
            .env("PAMIR_SKIP_MEMORY_LOCK", "1")
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let word = systemd.word()?;
    terminate(&relay)?;
    let ended = ended(relay)?;
    with_settings!({filters => vec![(r#"version="[^"]*""#, r#"version="[version]""#)]}, {
        assert_snapshot!(format!("{word}\n{ended}"), @r#"
        READY=1
        success: true
        exit_code: 0
        ----- stderr -----
         WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
         INFO pamir_relay: started version="[version]"
         INFO pamir_relay: ready
         INFO pamir_service_lifecycle::stop: stopping, asked by SIGTERM
        "#);
    });
    Ok(())
}

/// Run by hand, with no systemd, a service sends no word, writes its lines
/// plain, and stops at the signal a person's terminal sends as it does at
/// systemd's.
#[test]
fn runs_by_hand_with_no_systemd() -> Result<(), Box<dyn Error>> {
    let mut registry = clean(Command::new(get_cargo_bin("pamir")));
    let mut registry = Started(
        registry
            .arg("registry")
            .env("PAMIR_SKIP_MEMORY_LOCK", "1")
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let mut lines = BufReader::new(registry.0.stderr.take().ok_or("no standard error")?);
    let mut printed = String::new();
    while !printed.ends_with("ready\n") {
        if lines.read_line(&mut printed)? == 0 {
            return Err(format!("the registry ended before it was ready:\n{printed}").into());
        }
    }
    let pid = Pid::from_raw(i32::try_from(registry.0.id())?).ok_or("no process id")?;
    kill_process(pid, Signal::INT)?;
    lines.read_to_string(&mut printed)?;
    let status = registry.0.wait()?;
    with_settings!({filters => vec![(r#"version="[^"]*""#, r#"version="[version]""#)]}, {
        assert_snapshot!(format!("success: {}\n{printed}", status.success()), @r#"
        success: true
         WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
         INFO pamir_registry: started version="[version]"
         INFO pamir_registry: ready
         INFO pamir_service_lifecycle::stop: stopping, asked by SIGINT
        "#);
    });
    Ok(())
}

/// Where its standard error is the journal's stream, as `JOURNAL_STREAM`
/// names it, a service puts the journal's priority before each line. The
/// filter in `PAMIR_LOG` here lets Pamir's lines at `debug` through.
#[test]
fn logs_to_the_journal_with_priorities() -> Result<(), Box<dyn Error>> {
    let (journal, stream) = UnixStream::pair()?;
    let status = fstat(&stream)?;
    let registry = {
        let mut registry = clean(Command::new(get_cargo_bin("pamir")));
        registry
            .arg("registry")
            .env(
                "JOURNAL_STREAM",
                format!("{}:{}", status.st_dev, status.st_ino),
            )
            .env("PAMIR_LOG", "pamir=debug")
            .env("PAMIR_SKIP_MEMORY_LOCK", "1")
            .stderr(Stdio::from(OwnedFd::from(stream)));
        // The command holds its end of the stream until it is dropped, and
        // the test reads to the stream's end.
        Started(registry.spawn()?)
    };
    let mut lines = BufReader::new(journal);
    let mut logged = String::new();
    while !logged.ends_with("ready\n") {
        if lines.read_line(&mut logged)? == 0 {
            return Err(format!("the registry ended before it was ready:\n{logged}").into());
        }
    }
    terminate(&registry)?;
    lines.read_to_string(&mut logged)?;
    let ended = ended(registry)?;
    with_settings!({filters => vec![(r#"version="[^"]*""#, r#"version="[version]""#)]}, {
        assert_snapshot!(format!("{logged}{ended}"), @r#"
        <4> WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
        <7>DEBUG pamir_service_lifecycle::systemd: NOTIFY_SOCKET is unset, so no word goes to systemd
        <6> INFO pamir_registry: started version="[version]"
        <6> INFO pamir_registry: ready
        <6> INFO pamir_service_lifecycle::stop: stopping, asked by SIGTERM
        success: true
        exit_code: 0
        ----- stderr -----
        "#);
    });
    Ok(())
}

/// A filter in `PAMIR_LOG` that does not parse fails the start, so that a
/// slip in a drop-in is seen at once.
#[test]
fn refuses_a_level_it_cannot_read() {
    let mut registry = clean(Command::new(get_cargo_bin("pamir")));
    registry.arg("registry").env("PAMIR_LOG", "pamir=loud");
    assert_cmd_snapshot!(registry, @r#"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    ERROR pamir_service_lifecycle::run: the filter in PAMIR_LOG, `pamir=loud`, does not parse: error parsing level filter: expected one of "off", "error", "warn", "info", "debug", "trace", or a number 0-5
    "#);
}

/// A notify socket that is named and cannot be connected fails the start:
/// systemd would end a service that never says it is ready.
#[test]
fn refuses_a_notify_socket_it_cannot_use() -> Result<(), Box<dyn Error>> {
    let directory = tempdir()?;
    let mut registry = clean(Command::new(get_cargo_bin("pamir")));
    registry
        .arg("registry")
        .env("NOTIFY_SOCKET", directory.path().join("missing"))
        .env("PAMIR_SKIP_MEMORY_LOCK", "1");
    let path = directory.path().display().to_string();
    with_settings!({filters => vec![(path.as_str(), "[directory]")]}, {
        assert_cmd_snapshot!(registry, @"
        success: false
        exit_code: 1
        ----- stdout -----

        ----- stderr -----
         WARN pamir_service_lifecycle::run: memory is not locked, as PAMIR_SKIP_MEMORY_LOCK asks, for a test
        ERROR pamir_service_lifecycle::run: systemd's notify socket, `[directory]/missing`, could not be connected: No such file or directory (os error 2)
        ");
    });
    Ok(())
}

/// Under a finite limit on locked memory a service refuses to start, and
/// says what its unit sets. The limit is lowered for the test, so that it
/// is finite on any machine, a root's among them.
#[test]
fn refuses_a_finite_limit() {
    let mut registry = clean(Command::new("sh"));
    registry
        .arg("-c")
        .arg(r#"ulimit -l 64 && exec "$0" registry"#)
        .arg(get_cargo_bin("pamir"));
    assert_cmd_snapshot!(registry, @"
    success: false
    exit_code: 1
    ----- stdout -----

    ----- stderr -----
    ERROR pamir_service_lifecycle::run: the limit on locked memory is 65536 bytes, and the service locks all of its memory: its unit sets `LimitMEMLOCK=infinity`
    ");
}
