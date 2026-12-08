//! The control connection: a connection into `ingress.sock` whose frame is
//! `OpenControl`. The relay makes it, and netshim never dials. netshim holds
//! one at a time.
//!
//! netshim reports each path listener's file as it comes and goes, and the
//! lookups it refused at the names' limit. It keeps no queue of messages. It
//! keeps what it last told this connection, and writes what differs when the
//! connection can take a write. So a relay that does not read holds up
//! nothing else. netshim reads the relay's lists of the pods behind each
//! upstream.
//!
//! When the connection ends, [`Asking`] decides whether netshim moves a fresh
//! socket into place over `ingress.sock`. The move is the relay's cue to dial.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    pin::pin,
    rc::Rc,
};

use pamir_identifiers::{PodName, SocketName};
use pamir_wire_protocol::{
    frame::{MAXIMUM_LENGTH, NetshimControl, RelayControl, Version},
    socket::{ReadFrameError, read_frame, wait, write_now},
};
use rustix::{
    io::{Errno, read},
    net::{Shutdown, shutdown},
};
use tokio::{
    io::Interest,
    net::UnixStream,
    select,
    task::{coop::consume_budget, spawn_local},
};

use crate::{Shared, ingress, say::Fault, upstreams::Unnamed};

/// The way a control connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The relay closed its end.
    RelayClosed,
    /// netshim read a header that does not read, closed its end for writing,
    /// and then saw the relay close its end.
    BadHeader,
}

/// The state that decides when netshim moves a fresh socket into place over
/// `ingress.sock`. netshim moves when it holds no control connection, has
/// taken every connection waiting on the socket and read or given up each
/// one's frame, and something has happened since its last move: a control
/// connection ended, or connections were taken while it held none.
///
/// The rule for bad headers bounds the moves. After a control connection
/// netshim asked for ends for a header that does not read, it moves no more
/// until a control connection arrives unasked. Such a connection is the relay
/// having started again. A connection is asked for where netshim moved since
/// the last one arrived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asking {
    /// Whether netshim moved since the last control connection arrived.
    moved: bool,
    /// Whether something happened since the last move.
    owed: bool,
    /// Whether netshim moves no more until a connection arrives unasked.
    stopped: bool,
}

impl Asking {
    /// A control connection arrived. Returns whether netshim asked for it.
    pub fn arrived(&mut self) -> bool {
        let asked = self.moved;
        self.moved = false;
        self.owed = false;
        if !asked {
            self.stopped = false;
        }
        asked
    }

    /// The control connection ended, as `ended` says, and netshim had
    /// `asked` for it.
    pub fn ended(&mut self, ended: Ended, asked: bool) {
        match ended {
            Ended::BadHeader if asked => self.stopped = true,
            Ended::RelayClosed | Ended::BadHeader => self.owed = true,
        }
    }

    /// A connection was taken on `ingress.sock` while netshim held no control
    /// connection.
    pub fn taken_without_control(&mut self) {
        self.owed = true;
    }

    /// Whether netshim moves now. `holding` is whether it holds a control
    /// connection, and `settled` whether every connection waiting on the
    /// socket was taken and its frame read or given up.
    pub fn moves(&self, holding: bool, settled: bool) -> bool {
        !holding && settled && self.owed && !self.stopped
    }

    /// netshim moved a fresh socket into place.
    pub fn moving(&mut self) {
        self.owed = false;
        self.moved = true;
    }
}

/// Serves a control connection until it ends, and then records how.
pub(crate) async fn run(shared: Rc<Shared>, stream: UnixStream, asked: bool) {
    let ended = {
        let mut reading = pin!(read_messages(&shared, &stream));
        let mut writing = pin!(write_changes(&shared, &stream));
        select! {
            ended = &mut reading => ended,
            () = &mut writing => reading.await,
        }
    };
    if ended == Ended::BadHeader {
        // The relay's close is what says its watch is on, so netshim waits
        // for it before it may move.
        let _already_closed = shutdown(&stream, Shutdown::Write);
        read_to_end(&stream).await;
    }
    ingress::control_ended(&shared, ended, asked);
}

/// Reads the relay's messages until the connection ends, or until a header
/// that does not read. A message whose fields do not read is dropped, since
/// the next one can still be found.
///
/// The files a list's end no longer names are removed in a task of their
/// own, so a newer control connection that ends this task leaves the removal
/// to go on at its pace.
async fn read_messages(shared: &Rc<Shared>, stream: &UnixStream) -> Ended {
    // A list cut off by the connection's end removes nothing, so each
    // connection keeps the lists in progress on it.
    let mut lists = BTreeMap::new();
    loop {
        match read_frame(stream, RelayControl::header, None).await {
            Ok((header, fields)) => match header.fields(fields.as_slice()) {
                Ok(message) => {
                    let unnamed = apply(shared, message, &mut lists);
                    if !unnamed.is_empty() {
                        spawn_local(unnamed.remove());
                    }
                }
                Err(error) => shared.faults.first(
                    Fault::Message,
                    format_args!("netshim dropped a control message that does not read: {error}"),
                ),
            },
            Err(ReadFrameError::Header(error)) => {
                shared.faults.first(
                    Fault::ControlHeader,
                    format_args!(
                        "netshim closed a control connection whose header does not read: {error}"
                    ),
                );
                return Ended::BadHeader;
            }
            Err(ReadFrameError::Ended | ReadFrameError::TimedOut | ReadFrameError::Io(_)) => {
                return Ended::RelayClosed;
            }
        }
    }
}

/// Applies one of the relay's messages to the upstreams. `lists` holds the
/// pods named by each whole list in progress. Returns the files a list's end
/// no longer names, for the caller to remove.
fn apply(
    shared: &Rc<Shared>,
    message: RelayControl,
    lists: &mut BTreeMap<SocketName, BTreeSet<PodName>>,
) -> Unnamed {
    let mut upstreams = shared.upstreams.borrow_mut();
    match message {
        RelayControl::UpstreamPodsBegin { upstream } => {
            if upstreams.names_pods(&upstream) {
                lists.insert(upstream, BTreeSet::new());
            }
            Unnamed::default()
        }
        RelayControl::UpstreamPodAdd { upstream, pod } => {
            upstreams.add(shared, &upstream, &pod);
            if let Some(list) = lists.get_mut(&upstream) {
                list.insert(pod);
            }
            Unnamed::default()
        }
        RelayControl::UpstreamPodRemove { upstream, pod } => {
            upstreams.remove(&upstream, &pod);
            if let Some(list) = lists.get_mut(&upstream) {
                list.remove(&pod);
            }
            Unnamed::default()
        }
        RelayControl::UpstreamPodsEnd { upstream } => match lists.remove(&upstream) {
            Some(list) => upstreams.keep_only(&upstream, &list),
            None => Unnamed::default(),
        },
    }
}

/// Writes what differs from what this connection was last told, as the
/// connection takes it. Returns once a write fails.
async fn write_changes(shared: &Shared, stream: &UnixStream) {
    let mut told = vec![false; shared.listeners.borrow().len()];
    let mut from = 0;
    let mut reported = false;
    let mut out = Vec::with_capacity(MAXIMUM_LENGTH);
    let mut written = 0;
    let mut untold = Untold { shared, count: 0 };
    loop {
        if written == out.len() {
            untold.count = 0;
            out.clear();
            written = 0;
            match next_message(shared, &mut told, &mut from, &mut reported) {
                Some(message) => {
                    if let NetshimControl::DnsLookupsRefused { count } = message {
                        untold.count = count.get();
                    }
                    message.write(Version::CURRENT, &mut out);
                }
                None => {
                    shared.changed.notified().await;
                    continue;
                }
            }
        }
        match write_now(stream, out.get(written..).unwrap_or_default()).await {
            Ok(0) => {
                if wait(stream, Interest::WRITABLE).await.is_err() {
                    return;
                }
            }
            Ok(count) => written += count,
            Err(_) => return,
        }
    }
}

/// The next message for a connection that was last told `told` of the
/// listeners: a change to a listener; then, once, `ListenersReported`; then
/// the lookups refused since the last count. The look for a change starts at
/// `from`, past the last change found, and goes round, so a report of every
/// listener looks at each one about once.
fn next_message(
    shared: &Shared,
    told: &mut [bool],
    from: &mut usize,
    reported: &mut bool,
) -> Option<NetshimControl> {
    let listeners = shared.listeners.borrow();
    let count = listeners.len();
    for step in 0..count {
        let place = (*from + step) % count;
        if let (Some((listener, bound)), Some(told)) = (listeners.get(place), told.get_mut(place))
            && *bound != *told
        {
            *told = *bound;
            *from = place + 1;
            let listener = listener.name.clone();
            return Some(if *bound {
                NetshimControl::ListenerBound { listener }
            } else {
                NetshimControl::ListenerUnbound { listener }
            });
        }
    }
    if !*reported {
        *reported = true;
        return Some(NetshimControl::ListenersReported);
    }
    NonZeroU32::new(shared.refused.take()).map(|count| NetshimControl::DnsLookupsRefused { count })
}

/// A count of refused lookups in a message not yet written whole. It goes
/// back to the count not yet told when the message is not written: a write
/// fails, or the connection ends first.
struct Untold<'shared> {
    shared: &'shared Shared,
    count: u32,
}

impl Drop for Untold<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            let refused = &self.shared.refused;
            refused.set(refused.get().saturating_add(self.count));
            // A newer connection's writer may already wait for a change.
            self.shared.changed.notify_one();
        }
    }
}

/// Reads `stream` to its end, taking nothing from what it reads. Each read
/// first spends one unit of tokio's budget, so a relay that keeps writing
/// does not hold netshim's one thread.
async fn read_to_end(stream: &UnixStream) {
    let mut scratch = [0; 4096];
    loop {
        consume_budget().await;
        match read(stream, &mut scratch) {
            Ok(0) => return,
            Ok(_) | Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                if wait(stream, Interest::READABLE).await.is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}
