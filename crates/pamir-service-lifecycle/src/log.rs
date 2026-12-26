//! Logging: `tracing`'s events, written by `tracing-subscriber`'s own
//! format, with no time, to standard error. A unit's standard error is a
//! stream to the journal, which stamps each line with the time.
//!
//! Lines reach standard error through a writer of Pamir's own. Where
//! standard error is the journal's stream, the writer puts the journal's
//! priority before each line, so that `journalctl -p` finds a service's
//! errors, and it writes a newline within a line as `\n`, since journald
//! reads a priority from the start of every line it is given. journald
//! also cuts a line past its `LineMax=`, 48 KiB unless the host says
//! otherwise, and reads a priority at the start of the rest. The writer does
//! not guard that, since no line of Pamir's carries that much of another's
//! text.
//!
//! The writer sends without waiting while the service runs: a line the
//! stream has no room for is dropped and counted, and the count is logged
//! once a line gets through. This keeps a stalled journal from stalling the
//! event loop. Each unit's stream has a buffer of its own, so only a
//! service's own lines fill it. Once the service's future has returned, a
//! wait stops no work, and every line waits to be written, the one that says
//! why the service ended among them.
//!
//! The writer also holds back lines that other crates repeat, such as the
//! HTTP/2 libraries' warnings of what a peer sends, since a peer could
//! otherwise fill the log with them. It lets one line a minute through from
//! each place in their code, as [`LogLimit`] has it, with a line that counts
//! those held back ahead of the next.

use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fmt::{self, Display, Formatter},
    io, mem,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use rustix::{
    fs::fstat,
    io::{Errno, fcntl_dupfd_cloexec, write},
    net::{SendFlags, send},
};
use tracing::{Level, Metadata, Subscriber, callsite::Identifier, subscriber::set_global_default};
use tracing_subscriber::{
    EnvFilter,
    filter::{LevelFilter, ParseError},
    fmt::MakeWriter,
};

use crate::LogLimit;

/// The start of the target of every line of Pamir's own crates.
const PAMIRS: &str = "pamir";

/// The variable that holds the filter, in `tracing-subscriber`'s own
/// syntax. A drop-in sets it for a unit.
pub(crate) const LEVEL_VARIABLE: &str = "PAMIR_LOG";

/// The kind of stream standard error is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// The journal's stream.
    Journal,
    /// A terminal, a file, or a pipe.
    Plain,
}

/// `Journal` where `JOURNAL_STREAM` names standard error's device and inode,
/// as systemd sets it for a unit's standard error. A variable set but naming
/// another stream is one a service's own parent was given.
pub(crate) fn form(journal_stream: Option<&OsStr>, stderr: (u64, u64)) -> Form {
    let stream = journal_stream
        .and_then(OsStr::to_str)
        .and_then(|value| value.split_once(':'))
        .and_then(|(device, inode)| Some((device.parse().ok()?, inode.parse().ok()?)));
    match stream {
        Some(stream) if stream == stderr => Form::Journal,
        _ => Form::Plain,
    }
}

/// The journal's priority for a level, the priority of the same name.
/// `trace` shares `debug`'s.
pub(crate) fn priority(level: Level) -> u8 {
    match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    }
}

/// A line as the journal's stream takes it: its priority, each newline and
/// each NUL within it written as `\n` and `\0`, and its own newline last.
/// journald ends a line at either.
pub(crate) fn journal_line(priority: u8, line: &[u8]) -> Vec<u8> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let mut written = format!("<{priority}>").into_bytes();
    for &byte in line {
        match byte {
            b'\n' => written.extend_from_slice(b"\\n"),
            0 => written.extend_from_slice(b"\\0"),
            _ => written.push(byte),
        }
    }
    written.push(b'\n');
    written
}

/// A failure to read the filter in `PAMIR_LOG`.
#[derive(Debug)]
pub(crate) enum LogError {
    /// The variable is not text.
    NotText(OsString),
    /// The filter does not parse.
    Filter(String, ParseError),
    /// A directive is a bare word that is not a level, which would name a
    /// crate at `trace` and turn every other crate off.
    BareWord(String, String),
}

impl Display for LogError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            LogError::NotText(value) => write!(
                formatter,
                "the filter in {LEVEL_VARIABLE}, `{}`, is not text",
                value.to_string_lossy()
            ),
            LogError::Filter(value, error) => write!(
                formatter,
                "the filter in {LEVEL_VARIABLE}, `{value}`, does not parse: {error}"
            ),
            LogError::BareWord(value, word) => write!(
                formatter,
                "the filter in {LEVEL_VARIABLE}, `{value}`, has `{word}`, which is neither a \
                 level nor `target=level`"
            ),
        }
    }
}

impl Error for LogError {}

/// The filter `PAMIR_LOG` asks for, and `info` for every crate without it.
/// A filter that does not parse is refused, and not partly taken, so that a
/// slip in a drop-in is seen at once. `tracing-subscriber` reads a bare word
/// as a crate's name, so a level mistyped, as `warning` for `warn`, would
/// otherwise turn all logging off. A bare word is taken only as a level.
pub(crate) fn filter(pamir_log: Option<&OsStr>) -> Result<EnvFilter, LogError> {
    let Some(value) = pamir_log else {
        return Ok(default_filter());
    };
    let value = value
        .to_str()
        .ok_or_else(|| LogError::NotText(value.to_owned()))?;
    if let Some(word) = value.split(',').find(|directive| {
        !directive.is_empty()
            && !directive.contains(['=', '['])
            && directive.parse::<LevelFilter>().is_err()
    }) {
        return Err(LogError::BareWord(value.to_owned(), word.to_owned()));
    }
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse(value)
        .map_err(|error| LogError::Filter(value.to_owned(), error))
}

/// `info` for every crate.
pub(crate) fn default_filter() -> EnvFilter {
    EnvFilter::default().add_directive(LevelFilter::INFO.into())
}

/// Sets the program's subscriber.
pub(crate) fn start(writer: StandardError, filter: EnvFilter) {
    // Only a second subscriber is refused, and a program starts once.
    let _ = set_global_default(subscriber(writer, filter));
}

/// The stock format, with no time and no color, to `writer`, behind `filter`.
fn subscriber(writer: StandardError, filter: EnvFilter) -> impl Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(writer)
        .with_env_filter(filter)
        .finish()
}

/// The writer `tracing-subscriber` is given. A line is sent whole by the one
/// write the format makes of it. The count of lines dropped, and the rest of
/// a line sent in part, are behind a lock, since a job thread logs too.
#[derive(Clone)]
pub(crate) struct StandardError {
    shared: Arc<Shared>,
}

struct Shared {
    stream: OwnedFd,
    form: Form,
    /// Whether each line waits to be written, as it does once the service's
    /// future has returned.
    waiting: AtomicBool,
    state: Mutex<State>,
    /// The lines of other crates, by the place in the code that logs each.
    others: Mutex<LogLimit<Identifier>>,
}

#[derive(Default)]
struct State {
    /// Lines dropped since the last that got through.
    dropped: u64,
    /// The rest of a line sent in part. It goes ahead of any other line.
    unsent: Vec<u8>,
}

impl StandardError {
    /// A writer to `stream`.
    pub(crate) fn new(stream: OwnedFd, form: Form) -> StandardError {
        StandardError {
            shared: Arc::new(Shared {
                stream,
                form,
                waiting: AtomicBool::new(false),
                state: Mutex::new(State::default()),
                others: Mutex::new(LogLimit::new()),
            }),
        }
    }

    /// A writer to the process's standard error, held as a descriptor of the
    /// writer's own.
    pub(crate) fn open(journal_stream: Option<&OsStr>) -> io::Result<StandardError> {
        let stderr = io::stderr();
        let status = fstat(stderr.as_fd())?;
        let form = form(journal_stream, (status.st_dev, status.st_ino));
        Ok(StandardError::new(
            fcntl_dupfd_cloexec(stderr.as_fd(), 3)?,
            form,
        ))
    }

    /// Whether an event's line is written: gives how many lines from its place
    /// in the code were held back since the last, or nothing where this one is
    /// held back too. Pamir's own lines are never held back here, since Pamir
    /// limits those that a peer causes by what they say. Neither is a line at
    /// `debug` or `trace`, which someone asked for.
    fn takes(&self, metadata: &Metadata<'_>) -> Option<u64> {
        if metadata.target().starts_with(PAMIRS) || *metadata.level() > Level::INFO {
            return Some(0);
        }
        self.shared
            .others
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .log(metadata.callsite())
    }

    /// Writes one line, ending in its newline.
    pub(crate) fn write_line(&self, level: Level, line: &[u8]) {
        if self.shared.waiting.load(Ordering::Relaxed) {
            self.write_line_waiting(level, line);
            return;
        }
        let stream = self.shared.stream.as_fd();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.shared.form {
            Form::Plain => write_all(stream, line),
            Form::Journal => state.send(stream, &journal_line(priority(level), line)),
        }
    }

    /// Has every later line wait to be written. [`run`](fn@crate::run) calls it
    /// once the service's future has returned, when a wait stops no work.
    pub(crate) fn wait_from_now(&self) {
        self.shared.waiting.store(true, Ordering::Relaxed);
    }

    /// Writes one line, and waits until it is written. The panic hook waits so,
    /// since it is ending the process anyway, and its line is the one most
    /// wanted. The rest of a line sent in part goes first, so the line starts a
    /// line of its own.
    pub(crate) fn write_line_waiting(&self, level: Level, line: &[u8]) {
        let stream = self.shared.stream.as_fd();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.shared.form {
            Form::Plain => write_all(stream, line),
            Form::Journal => {
                write_all(stream, &mem::take(&mut state.unsent));
                write_all(stream, &journal_line(priority(level), line));
            }
        }
    }

    /// Writes the rest of a line sent in part, and the count of lines dropped,
    /// waiting for room. [`run`](fn@crate::run) calls it as the process ends,
    /// when a wait stops no work.
    pub(crate) fn finish(&self) {
        let stream = self.shared.stream.as_fd();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        write_all(stream, &mem::take(&mut state.unsent));
        if state.dropped > 0 {
            write_all(
                stream,
                &journal_line(4, dropped_notice(state.dropped).as_bytes()),
            );
            state.dropped = 0;
        }
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped
    }
}

impl State {
    fn send(&mut self, stream: BorrowedFd<'_>, line: &[u8]) {
        if !self.finish(stream) {
            self.dropped += 1;
            return;
        }
        if self.dropped > 0 {
            let notice = journal_line(4, dropped_notice(self.dropped).as_bytes());
            match send_some(stream, &notice) {
                Sent::Whole => self.dropped = 0,
                Sent::Part(sent) => {
                    self.unsent = notice[sent..].to_vec();
                    self.dropped = 1;
                    return;
                }
                Sent::Nothing => {
                    self.dropped += 1;
                    return;
                }
            }
        }
        match send_some(stream, line) {
            Sent::Whole => {}
            Sent::Part(sent) => self.unsent = line[sent..].to_vec(),
            Sent::Nothing => self.dropped += 1,
        }
    }

    /// Sends the rest of a line sent in part, and says whether nothing is
    /// left of it.
    fn finish(&mut self, stream: BorrowedFd<'_>) -> bool {
        if self.unsent.is_empty() {
            return true;
        }
        match send_some(stream, &self.unsent) {
            Sent::Whole => {
                self.unsent.clear();
                true
            }
            Sent::Part(sent) => {
                self.unsent.drain(..sent);
                false
            }
            Sent::Nothing => false,
        }
    }
}

/// The line that counts what was dropped, in the stock format.
fn dropped_notice(dropped: u64) -> String {
    match dropped {
        1 => " WARN pamir_service_lifecycle::log: 1 line was dropped, since the journal had no \
               room for it\n"
            .to_owned(),
        _ => format!(
            " WARN pamir_service_lifecycle::log: {dropped} lines were dropped, since the \
             journal had no room for them\n"
        ),
    }
}

/// The line that counts what was held back, in the stock format, for a line
/// at `level`.
fn held_notice(level: Level, held: u64) -> String {
    let lines = match held {
        1 => "1 line".to_owned(),
        _ => format!("{held} lines"),
    };
    format!(
        "{level:>5} pamir_service_lifecycle::log: held back {lines} like the next one, since the \
         last\n"
    )
}

/// How much of a send went.
enum Sent {
    Whole,
    Part(usize),
    Nothing,
}

/// Sends what the stream has room for now. A stream that is full, or broken,
/// takes nothing.
fn send_some(stream: BorrowedFd<'_>, bytes: &[u8]) -> Sent {
    loop {
        match send(stream, bytes, SendFlags::DONTWAIT | SendFlags::NOSIGNAL) {
            Ok(sent) if sent == bytes.len() => return Sent::Whole,
            Ok(0) => return Sent::Nothing,
            Ok(sent) => return Sent::Part(sent),
            Err(Errno::INTR) => {}
            Err(_) => return Sent::Nothing,
        }
    }
}

/// Writes all of `bytes`, as an ordinary write does, waiting where the
/// stream is full: on a terminal, a file, or a pipe, a person or a test is
/// reading.
fn write_all(stream: BorrowedFd<'_>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match write(stream, bytes) {
            Ok(0) => return,
            Ok(written) => bytes = &bytes[written..],
            Err(Errno::INTR) => {}
            Err(_) => return,
        }
    }
}

impl<'a> MakeWriter<'a> for StandardError {
    type Writer = Line<'a>;

    fn make_writer(&'a self) -> Line<'a> {
        Line {
            writer: self,
            level: Level::INFO,
            held: Some(0),
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Line<'a> {
        Line {
            writer: self,
            level: *meta.level(),
            held: self.takes(meta),
        }
    }
}

/// One event's line, at its level.
pub(crate) struct Line<'a> {
    writer: &'a StandardError,
    level: Level,
    /// How many lines like this were held back since the last, or none where
    /// this one is held back too.
    held: Option<u64>,
}

impl io::Write for Line<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(held) = self.held {
            if held > 0 {
                let notice = held_notice(self.level, held);
                self.writer.write_line(self.level, notice.as_bytes());
            }
            self.writer.write_line(self.level, bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, ffi::OsStr, time::Duration};

    use insta::assert_snapshot;
    use rustix::{
        io::Errno,
        net::{
            AddressFamily, RecvFlags, SocketFlags, SocketType, recv, socketpair,
            sockopt::{set_socket_recv_buffer_size, set_socket_send_buffer_size},
        },
    };
    use std::thread::Builder;

    use tokio::time::advance;
    use tracing::{Level, debug, info, subscriber::set_default, warn};

    use super::{Form, StandardError, filter, form, journal_line, priority, subscriber};

    /// The journal's stream, another stream, and a variable that names none.
    #[test]
    fn knows_the_journals_stream() {
        let stderr = (64769, 4056075327);
        let cases = [
            Some("64769:4056075327"),
            Some("64769:1"),
            Some("journal"),
            None,
        ];
        let found = cases
            .iter()
            .map(|value| format!("{value:?}: {:?}", form(value.map(OsStr::new), stderr)))
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!(found, @r#"
        Some("64769:4056075327"): Journal
        Some("64769:1"): Plain
        Some("journal"): Plain
        None: Plain
        "#);
    }

    /// Each level's priority, and a line with a newline and a NUL in its
    /// message.
    #[test]
    fn writes_a_journal_line() {
        let priorities = [
            Level::ERROR,
            Level::WARN,
            Level::INFO,
            Level::DEBUG,
            Level::TRACE,
        ]
        .iter()
        .map(|level| format!("{level}: {}", priority(*level)))
        .collect::<Vec<_>>()
        .join(", ");
        let line = journal_line(6, b" INFO pamird: a pod's file\n<2>forged\0 here\n");
        assert_snapshot!(
            format!("{priorities}\n{}", String::from_utf8_lossy(&line)),
            @r"
        ERROR: 3, WARN: 4, INFO: 6, DEBUG: 7, TRACE: 7
        <6> INFO pamird: a pod's file\n<2>forged\0 here
        "
        );
    }

    /// Unset, one level, a target, and a filter that does not parse.
    #[test]
    fn reads_the_filter() {
        let cases = [
            None,
            Some("debug"),
            Some("pamir=debug"),
            Some("info,h2=debug"),
            Some("pamir=loud"),
            Some("warning"),
            Some("info "),
        ];
        let read = cases
            .iter()
            .map(|value| match filter(value.map(OsStr::new)) {
                Ok(filter) => format!("{value:?}: {filter}"),
                Err(error) => format!("{value:?}: {error}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!(read, @r#"
        None: info
        Some("debug"): debug
        Some("pamir=debug"): pamir=debug
        Some("info,h2=debug"): h2=debug,info
        Some("pamir=loud"): the filter in PAMIR_LOG, `pamir=loud`, does not parse: error parsing level filter: expected one of "off", "error", "warn", "info", "debug", "trace", or a number 0-5
        Some("warning"): the filter in PAMIR_LOG, `warning`, has `warning`, which is neither a level nor `target=level`
        Some("info "): the filter in PAMIR_LOG, `info `, has `info `, which is neither a level nor `target=level`
        "#);
    }

    /// A line that another crate repeats is held back after the first, and
    /// after a minute the next follows a line that counts them. Each place in
    /// the crate's code is held to that apart. Pamir's own lines are all
    /// written, and so are another crate's at `debug`, where the filter asks
    /// for them. tokio's clock is paused, and moved by the test.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn holds_back_what_another_crate_repeats() -> Result<(), Box<dyn Error>> {
        let (writing, reading) = socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let writer = StandardError::new(writing, Form::Journal);
        let filter = filter(Some(OsStr::new("info,h2=debug")))?;
        let logging = set_default(subscriber(writer, filter));
        for seconds in [0, 30, 29, 1, 60] {
            advance(Duration::from_secs(seconds)).await;
            for number in 0..2 {
                warn!(target: "h2::proto::ping_pong", seconds, number, "a ping");
            }
        }
        for number in 0..2 {
            info!(target: "tonic::status", number, "a header");
            debug!(target: "h2::proto::settings", number, "a frame");
            warn!(target: "pamir_worker::relay", number, "a message");
        }
        drop(logging);
        let mut buffer = [0; 8192];
        let (length, _) = recv(&reading, &mut buffer, RecvFlags::empty())?;
        assert_snapshot!(String::from_utf8_lossy(&buffer[..length]), @"
        <4> WARN h2::proto::ping_pong: a ping seconds=0 number=0
        <4> WARN pamir_service_lifecycle::log: held back 5 lines like the next one, since the last
        <4> WARN h2::proto::ping_pong: a ping seconds=1 number=0
        <4> WARN pamir_service_lifecycle::log: held back 1 line like the next one, since the last
        <4> WARN h2::proto::ping_pong: a ping seconds=60 number=0
        <6> INFO tonic::status: a header number=0
        <7>DEBUG h2::proto::settings: a frame number=0
        <4> WARN pamir_worker::relay: a message number=0
        <7>DEBUG h2::proto::settings: a frame number=1
        <4> WARN pamir_worker::relay: a message number=1
        ");
        Ok(())
    }

    /// Once the service has ended, a line waits for room on a full stream,
    /// where it would have been dropped before, and the count of what was
    /// dropped follows it at the end.
    #[test]
    fn the_last_lines_wait_for_room() -> Result<(), Box<dyn Error>> {
        let (writing, reading) = socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_send_buffer_size(&writing, 4096)?;
        let writer = StandardError::new(writing, Form::Journal);
        let line = format!(" INFO pamir_relay: {}\n", "a".repeat(100));
        let mut written = 0;
        while writer.dropped() == 0 && written < 100_000 {
            writer.write_line(Level::INFO, line.as_bytes());
            written += 1;
        }
        // The reader starts only once the stream is full, and reads until the
        // count arrives.
        let reader = Builder::new().spawn(move || -> Result<String, String> {
            let mut received = Vec::new();
            let mut buffer = [0; 4096];
            while !received.ends_with(b"no room for it\n") {
                match recv(&reading, &mut buffer, RecvFlags::empty()) {
                    Ok((0, _)) => break,
                    Ok((length, _)) => received.extend_from_slice(&buffer[..length]),
                    Err(error) => return Err(error.to_string()),
                }
            }
            String::from_utf8(received).map_err(|error| error.to_string())
        })?;
        writer.wait_from_now();
        writer.write_line(Level::ERROR, b"ERROR pamir_relay: why it ended\n");
        writer.finish();
        let received = reader.join().map_err(|_| "the reader panicked")??;
        let lines: Vec<&str> = received.lines().collect();
        assert_snapshot!(lines[lines.len() - 2..].join("\n"), @"
        <3>ERROR pamir_relay: why it ended
        <4> WARN pamir_service_lifecycle::log: 1 line was dropped, since the journal had no room for it
        ");
        Ok(())
    }

    /// A line longer than the stream holds is sent in part, and its rest goes
    /// ahead of any later line, so that no line is cut in two. Each later line
    /// the stream has no room for while the rest is owed is dropped and
    /// counted, and the count arrives once there is room again, before the
    /// next line.
    #[test]
    fn finishes_a_line_sent_in_part() -> Result<(), Box<dyn Error>> {
        let (writing, reading) = socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_send_buffer_size(&writing, 4096)?;
        let writer = StandardError::new(writing, Form::Journal);
        let long = format!(" INFO pamir_relay: {}\n", "a".repeat(64 * 1024));
        writer.write_line(Level::INFO, long.as_bytes());
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        let mut written: u64 = 0;
        // Each turn reads all the stream holds and then writes one line, until
        // a line arrives.
        let last = loop {
            loop {
                match recv(&reading, &mut buffer, RecvFlags::DONTWAIT) {
                    Ok((length, _)) if length > 0 => {
                        received.extend_from_slice(&buffer[..length]);
                    }
                    Ok(_) | Err(Errno::AGAIN) => break,
                    Err(error) => return Err(error.into()),
                }
            }
            if received.ends_with(format!("next {written}\n").as_bytes()) {
                break written;
            }
            written += 1;
            writer.write_line(
                Level::INFO,
                format!(" INFO pamir_relay: next {written}\n").as_bytes(),
            );
        };
        let received = String::from_utf8(received)?;
        let lines: Vec<&str> = received.lines().collect();
        let long_line = String::from_utf8(journal_line(6, long.as_bytes()))?;
        let dropped: u64 = lines
            .iter()
            .filter_map(|line| {
                line.strip_prefix("<4> WARN pamir_service_lifecycle::log: ")
                    .and_then(|notice| notice.split(' ').next())
                    .and_then(|count| count.parse::<u64>().ok())
            })
            .sum();
        let whole = lines.iter().all(|line| {
            *line == long_line.trim_end()
                || line.starts_with("<4> WARN pamir_service_lifecycle::log: ")
                || line.starts_with("<6> INFO pamir_relay: next ")
        });
        assert_snapshot!(
            format!(
                "the long line first, and whole: {}\nevery line whole: {whole}\nlines written \
                 after it and not received, counted: {}\nthe last line the last written: {}",
                lines.first() == Some(&long_line.trim_end()),
                dropped == last - 1,
                lines.last() == Some(&format!("<6> INFO pamir_relay: next {last}").as_str())
            ),
            @"
        the long line first, and whole: true
        every line whole: true
        lines written after it and not received, counted: true
        the last line the last written: true
        "
        );
        Ok(())
    }

    /// The writer over one end of a socket pair whose buffers are small, with
    /// nothing reading the other. Lines are written until one is dropped.
    /// Once the other end is read, the next line arrives after one that
    /// gives the count, and every line that arrived is whole.
    #[test]
    fn drops_a_line_the_stream_does_not_take() -> Result<(), Box<dyn Error>> {
        let (writing, reading) = socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_send_buffer_size(&writing, 4096)?;
        set_socket_recv_buffer_size(&reading, 4096)?;
        let writer = StandardError::new(writing, Form::Journal);
        let line = format!(" INFO pamir_relay: {}\n", "a".repeat(100));
        let mut written = 0;
        while writer.dropped() == 0 && written < 100_000 {
            writer.write_line(Level::INFO, line.as_bytes());
            written += 1;
        }
        let read_all = || -> Result<Vec<u8>, Box<dyn Error>> {
            let mut received = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                match recv(&reading, &mut buffer, RecvFlags::DONTWAIT) {
                    Ok((0, _)) => return Ok(received),
                    Ok((length, _)) => received.extend_from_slice(&buffer[..length]),
                    Err(Errno::AGAIN) => return Ok(received),
                    Err(error) => return Err(error.into()),
                }
            }
        };
        let mut received = read_all()?;
        writer.write_line(Level::INFO, b" INFO pamir_relay: after\n");
        received.extend(read_all()?);
        let received = String::from_utf8(received)?;
        let lines: Vec<&str> = received.lines().collect();
        let expected = String::from_utf8(journal_line(6, line.as_bytes()))?;
        let whole = lines
            .iter()
            .filter(|received| **received == expected.trim_end())
            .count();
        assert_snapshot!(
            format!(
                "every line whole: {}\nthe last two:\n{}",
                whole == written - 1 && whole == lines.len() - 2,
                lines[lines.len() - 2..].join("\n")
            ),
            @"
        every line whole: true
        the last two:
        <4> WARN pamir_service_lifecycle::log: 1 line was dropped, since the journal had no room for it
        <6> INFO pamir_relay: after
        "
        );
        Ok(())
    }
}
