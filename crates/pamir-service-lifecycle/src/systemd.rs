//! The words a service sends systemd: that it is ready, that it is alive,
//! and that it is stopping. Each is a datagram of text on the socket
//! `NOTIFY_SOCKET` names. systemd documents the protocol as stable, and as
//! one a program may write for itself, so Pamir takes no library for it.
//!
//! The socket's queue is the host's, shared by every service that sends
//! systemd a word, and a send waits while the queue is full, as it is while
//! systemd is not reading. So one task on the loop sends every word, and a
//! full queue holds that task and no other. Each word is sent once while the
//! service runs. At its end, a word marked and not yet sent may go a second
//! time, which systemd ignores.
//!
//! The watchdog's word comes from the loop, so a loop that hangs sends none and
//! systemd restarts the service. A word sent from a thread of its own goes on
//! arriving through a hang. The notifier is held in an `Rc`. Neither the `Rc`
//! nor [`Service`](crate::Service) holding it is `Send`, so the compiler keeps
//! the notifier on the loop's thread.

use std::{
    cell::Cell,
    error::Error,
    ffi::{OsStr, OsString},
    fmt::{self, Display, Formatter},
    future::pending,
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram as StdDatagram},
        },
    },
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use tokio::{
    net::UnixDatagram,
    select,
    sync::Notify,
    time::{Instant, Interval, MissedTickBehavior, interval_at},
};
use tracing::{debug, warn};

use crate::Stop;

/// The address `NOTIFY_SOCKET` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotifyAddress {
    /// A socket file.
    Path(PathBuf),
    /// A name in the abstract namespace, where the variable begins with `@`.
    Abstract(Vec<u8>),
}

/// A failure to set up the words to systemd. It ends the start.
#[derive(Debug)]
pub(crate) enum NotifyError {
    /// `NOTIFY_SOCKET` is neither an absolute path nor an abstract name.
    Address(OsString),
    /// The socket could not be connected.
    Connect(OsString, io::Error),
    /// `WATCHDOG_USEC` is not a positive number of microseconds.
    Interval(OsString),
    /// `WATCHDOG_PID` is not a process id.
    Process(OsString),
}

impl Display for NotifyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            NotifyError::Address(value) => write!(
                formatter,
                "NOTIFY_SOCKET is `{}`, which is neither an absolute path nor an abstract name",
                value.to_string_lossy()
            ),
            NotifyError::Connect(value, error) => write!(
                formatter,
                "systemd's notify socket, `{}`, could not be connected: {error}",
                value.to_string_lossy()
            ),
            NotifyError::Interval(value) => write!(
                formatter,
                "WATCHDOG_USEC is `{}`, and not a positive number of microseconds",
                value.to_string_lossy()
            ),
            NotifyError::Process(value) => write!(
                formatter,
                "WATCHDOG_PID is `{}`, and not a process id",
                value.to_string_lossy()
            ),
        }
    }
}

impl Error for NotifyError {}

/// Reads the address in `NOTIFY_SOCKET`. systemd also names a socket by a
/// virtual machine's address, which no service of Pamir's is given.
pub(crate) fn notify_address(value: &OsStr) -> Result<NotifyAddress, NotifyError> {
    let bytes = value.as_bytes();
    match bytes.first() {
        Some(b'/') => Ok(NotifyAddress::Path(PathBuf::from(value))),
        Some(b'@') => Ok(NotifyAddress::Abstract(bytes[1..].to_vec())),
        _ => Err(NotifyError::Address(value.to_owned())),
    }
}

/// How often the watchdog's word goes: half of `WATCHDOG_USEC`, where
/// `WATCHDOG_PID` is unset or names this process, `own`. The unit's
/// `WatchdogSec=` sets the variable, so the interval is written in one place.
pub(crate) fn watchdog_tick(
    microseconds: Option<&OsStr>,
    process: Option<&OsStr>,
    own: u32,
) -> Result<Option<Duration>, NotifyError> {
    let Some(microseconds) = microseconds else {
        return Ok(None);
    };
    if let Some(process) = process {
        let named = process
            .to_str()
            .and_then(|process| process.parse::<u32>().ok())
            .ok_or_else(|| NotifyError::Process(process.to_owned()))?;
        if named != own {
            return Ok(None);
        }
    }
    let interval = microseconds
        .to_str()
        .and_then(|microseconds| microseconds.parse::<u64>().ok())
        .filter(|microseconds| *microseconds > 0)
        .ok_or_else(|| NotifyError::Interval(microseconds.to_owned()))?;
    Ok(Some(Duration::from_micros(interval) / 2))
}

/// The connection to systemd, held by the loop.
pub(crate) struct Notifier {
    /// The socket, connected, or `None` where no systemd waits for words.
    socket: Option<UnixDatagram>,
    ready: Cell<Word>,
    stopping: Cell<Word>,
    /// Wakes the task that sends, once a word is marked.
    marked: Notify,
    /// Whether a failed send has been logged, so that a socket that is gone
    /// is reported once and not at every tick.
    reported: Cell<bool>,
    /// Whether the watchdog is answered no more, since the service has
    /// failed.
    silent: Cell<bool>,
}

/// Where a word stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Word {
    Unmarked,
    Marked,
    Sent,
}

impl Notifier {
    /// Connects to the socket `NOTIFY_SOCKET` names, or to none where it is
    /// unset. A socket that is named and cannot be used is a failed start:
    /// systemd ends a service that never says it is ready, so ending it now
    /// gives the reason. The socket is connected once, so that each word is
    /// one system call.
    pub(crate) fn connect(value: Option<&OsStr>) -> Result<Rc<Notifier>, NotifyError> {
        let socket = match value {
            None => {
                debug!("NOTIFY_SOCKET is unset, so no word goes to systemd");
                None
            }
            Some(value) => {
                debug!("words to systemd go to `{}`", value.to_string_lossy());
                let address = notify_address(value)?;
                let connected = || -> io::Result<UnixDatagram> {
                    let socket = StdDatagram::unbound()?;
                    match &address {
                        NotifyAddress::Path(path) => socket.connect(path)?,
                        NotifyAddress::Abstract(name) => {
                            socket.connect_addr(&SocketAddr::from_abstract_name(name)?)?;
                        }
                    }
                    socket.set_nonblocking(true)?;
                    UnixDatagram::from_std(socket)
                };
                Some(connected().map_err(|error| NotifyError::Connect(value.to_owned(), error))?)
            }
        };
        Ok(Rc::new(Notifier {
            socket,
            ready: Cell::new(Word::Unmarked),
            stopping: Cell::new(Word::Unmarked),
            marked: Notify::new(),
            reported: Cell::new(false),
            silent: Cell::new(false),
        }))
    }

    /// Marks `READY=1` to be sent. A word already marked or sent is not
    /// marked again.
    pub(crate) fn ready(&self) {
        Self::mark(&self.ready);
        self.marked.notify_one();
    }

    fn mark(word: &Cell<Word>) {
        if word.get() == Word::Unmarked {
            word.set(Word::Marked);
        }
    }

    /// Sends each word marked, in turn, and `WATCHDOG=1` at each tick, for as
    /// long as the loop runs. `STOPPING=1` is marked once `stop` resolves. A
    /// send waits here and nowhere else.
    pub(crate) async fn run(self: Rc<Self>, tick: Option<Duration>, mut stop: Stop) {
        if self.socket.is_none() {
            return;
        }
        // The first tick is one tick after the start, so that a
        // service says it is ready before it says it is alive. systemd counts
        // the watchdog only once a service is ready.
        let mut ticks = tick.map(|tick| {
            let mut ticks = interval_at(Instant::now() + tick, tick);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticks
        });
        loop {
            self.send_marked().await;
            select! {
                () = self.marked.notified() => {}
                // A tick already awaited when the service fell silent is
                // let pass too.
                () = next_tick(&mut ticks) => {
                    if !self.silent.get() {
                        self.send(b"WATCHDOG=1").await;
                    }
                }
                () = stop.requested(), if self.stopping.get() == Word::Unmarked => {
                    Self::mark(&self.stopping);
                }
            }
        }
    }

    /// Answers the watchdog no more. A service whose future has failed waits
    /// for its threads, and one that is stuck is then ended by the watchdog,
    /// within the unit's interval, and restarted.
    pub(crate) fn fall_silent(&self) {
        self.silent.set(true);
    }

    /// Sends what is still marked, at the end of a service, so that the word
    /// that it is stopping is not lost to the loop ending.
    pub(crate) async fn finish(&self, stop: &Stop) {
        if stop.is_requested() {
            Self::mark(&self.stopping);
        }
        self.send_marked().await;
    }

    async fn send_marked(&self) {
        for (word, text) in [
            (&self.ready, &b"READY=1"[..]),
            (&self.stopping, &b"STOPPING=1"[..]),
        ] {
            if word.get() == Word::Marked {
                self.send(text).await;
                word.set(Word::Sent);
            }
        }
    }

    async fn send(&self, text: &[u8]) {
        let Some(socket) = &self.socket else {
            return;
        };
        if let Err(error) = socket.send(text).await
            && !self.reported.replace(true)
        {
            warn!(
                "a word to systemd could not be sent, and later ones that fail are not \
                 logged: {error}"
            );
        }
    }
}

/// The next tick, or never where there is no watchdog.
async fn next_tick(ticks: &mut Option<Interval>) {
    match ticks {
        Some(ticks) => {
            ticks.tick().await;
        }
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error, ffi::OsStr, io::ErrorKind, os::unix::net::UnixDatagram as StdDatagram,
        rc::Rc, time::Duration,
    };

    use insta::assert_snapshot;
    use tempfile::tempdir;
    use tokio::{
        net::UnixDatagram,
        sync::watch,
        task::{LocalSet, spawn_local},
        time::sleep,
    };

    use super::{Notifier, NotifyAddress, notify_address, watchdog_tick};
    use crate::Stop;

    /// A path, an abstract name, and the forms it does not take.
    #[test]
    fn reads_the_notify_address() {
        let read = [
            "/run/systemd/notify",
            "@/org/freedesktop/systemd1/notify",
            "notify",
            "",
        ]
        .iter()
        .map(|value| match notify_address(OsStr::new(value)) {
            Ok(NotifyAddress::Path(path)) => format!("{value:?}: the path {path:?}"),
            Ok(NotifyAddress::Abstract(name)) => format!(
                "{value:?}: the abstract name {:?}",
                String::from_utf8_lossy(&name)
            ),
            Err(error) => format!("{value:?}: {error}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
        assert_snapshot!(read, @r#"
        "/run/systemd/notify": the path "/run/systemd/notify"
        "@/org/freedesktop/systemd1/notify": the abstract name "/org/freedesktop/systemd1/notify"
        "notify": NOTIFY_SOCKET is `notify`, which is neither an absolute path nor an abstract name
        "": NOTIFY_SOCKET is ``, which is neither an absolute path nor an abstract name
        "#);
    }

    /// Half the interval, none where it is unset or another process's, and
    /// a refusal of what is not a number.
    #[test]
    fn reads_the_watchdog_interval() {
        let cases = [
            (None, None),
            (Some("10000000"), None),
            (Some("10000000"), Some("4242")),
            (Some("10000000"), Some("1")),
            (Some("1"), None),
            (Some("ten"), None),
            (Some("0"), None),
            (Some("10000000"), Some("init")),
        ];
        let read = cases
            .iter()
            .map(|(microseconds, process)| {
                match watchdog_tick(microseconds.map(OsStr::new), process.map(OsStr::new), 4242) {
                    Ok(tick) => format!("{microseconds:?}, {process:?}: {tick:?}"),
                    Err(error) => format!("{microseconds:?}, {process:?}: {error}"),
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!(read, @r#"
        None, None: None
        Some("10000000"), None: Some(5s)
        Some("10000000"), Some("4242"): Some(5s)
        Some("10000000"), Some("1"): None
        Some("1"), None: Some(500ns)
        Some("ten"), None: WATCHDOG_USEC is `ten`, and not a positive number of microseconds
        Some("0"), None: WATCHDOG_USEC is `0`, and not a positive number of microseconds
        Some("10000000"), Some("init"): WATCHDOG_PID is `init`, and not a process id
        "#);
    }

    /// Once the service has failed, the watchdog goes unanswered, while the
    /// other words still go. The clock is paused, and runs on whenever the
    /// loop has nothing to do, so the ticks pass at once.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn falls_silent_once_the_service_fails() -> Result<(), Box<dyn Error>> {
        LocalSet::new().run_until(silent()).await
    }

    async fn silent() -> Result<(), Box<dyn Error>> {
        let directory = tempdir()?;
        let path = directory.path().join("notify");
        let systemd = UnixDatagram::bind(&path)?;
        let notifier = Notifier::connect(Some(path.as_os_str()))?;
        let (requested, stop) = watch::channel(false);
        spawn_local(Rc::clone(&notifier).run(Some(Duration::from_millis(100)), Stop::new(stop)));
        notifier.ready();
        let mut words = Vec::new();
        let mut buffer = [0; 32];
        for _ in 0..2 {
            let length = systemd.recv(&mut buffer).await?;
            words.push(String::from_utf8_lossy(&buffer[..length]).into_owned());
        }
        notifier.fall_silent();
        sleep(Duration::from_secs(10)).await;
        requested.send_replace(true);
        let length = systemd.recv(&mut buffer).await?;
        words.push(String::from_utf8_lossy(&buffer[..length]).into_owned());
        assert_snapshot!(words.join(", "), @"READY=1, WATCHDOG=1, STOPPING=1");
        Ok(())
    }

    /// A queue that other senders have filled, and that no one reads, holds
    /// the word and not the loop: another task runs to its end while the word
    /// waits, and the word arrives once the queue is read.
    #[tokio::test(flavor = "current_thread")]
    async fn a_full_queue_holds_the_word_and_not_the_loop() -> Result<(), Box<dyn Error>> {
        LocalSet::new().run_until(full_queue()).await
    }

    async fn full_queue() -> Result<(), Box<dyn Error>> {
        let directory = tempdir()?;
        let path = directory.path().join("notify");
        let systemd = UnixDatagram::bind(&path)?;
        // One sender fills only its own share of the queue, so senders are
        // added until a new one can queue nothing.
        let mut queued = 0;
        loop {
            let sender = StdDatagram::unbound()?;
            sender.set_nonblocking(true)?;
            let mut sent = 0;
            loop {
                match sender.send_to(b"OTHER=1", &path) {
                    Ok(_) => sent += 1,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            }
            queued += sent;
            if sent == 0 {
                break;
            }
        }
        let notifier = Notifier::connect(Some(path.as_os_str()))?;
        let (_requested, stop) = watch::channel(false);
        spawn_local(Rc::clone(&notifier).run(None, Stop::new(stop)));
        notifier.ready();
        let other = spawn_local(async { "ran" }).await?;
        let mut buffer = [0; 32];
        let mut read = 0;
        let word = loop {
            let length = systemd.recv(&mut buffer).await?;
            read += 1;
            if &buffer[..length] != b"OTHER=1" {
                break String::from_utf8_lossy(&buffer[..length]).into_owned();
            }
        };
        assert_snapshot!(
            format!("another task: {other}\nthe word: {word}, after all the others: {}", read == queued + 1),
            @"
        another task: ran
        the word: READY=1, after all the others: true
        "
        );
        Ok(())
    }
}
