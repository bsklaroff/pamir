//! The worker role's end of the relay API: the socket the relay dials, the sync
//! stream that keeps the relay in step on the connection it dials with, and
//! what the relay last said. The worker role holds one connection at a time,
//! and calls the service that the relay serves on it.
//!
//! The worker role sends the relay the machine and each namespace, which the
//! worker's records hold as configs, and each run whose directories are made,
//! which the pod runner says. No record says so of a run. At pamird's start the
//! runs to send are those that the records show as running: a run cannot have
//! begun to run without its directories, and one that was still starting is
//! ended by the start. So the list is whole as soon as the store is open.
//!
//! pamird is root, and the relay is the program no one trusts. So each message
//! is of a bounded length, a status counts only for a run that the relay was
//! sent, and each kind of line that the relay causes is logged once a minute at
//! most, with none of the relay's text.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display, Formatter},
    ops::ControlFlow,
    sync::Mutex,
};

use pamir_grpc_transport::{
    Connection, outbox,
    sync::{Behind, ListError, STREAM_BUFFER, Sending, Told, changes, full_list},
};
use pamir_identifiers::RunNumber;
use pamir_records::{
    control::fill_worker_config,
    messages::{MessageError, relay},
    shared::{
        PodKey,
        schema::{PodRunState, UnboundPort},
    },
    worker::{Effect, WorkerState},
};
use pamir_relay_api::{
    Machine, MachineAnswer, RunStatus, SCHEMA_HASH, ShapeError, Status, client,
    schema::{
        Complete, GetRelayRequest, MachineStatus, NamespaceRemoved, PodRemoved, SyncRequest,
        SyncResponse, relay_service_client::RelayServiceClient, sync_request::Statement,
        sync_response,
    },
};
use pamir_service_lifecycle::{LogLimit, socket::hold_one};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tracing::{debug, error, warn};

use crate::role::{RelayAnswer, WorkerRole, lock};

/// The worker role's state for the relay.
#[derive(Default)]
pub(crate) struct RelayEnd {
    /// The runs the relay is sent, each under its pod's names. The relay holds
    /// one run of a pod.
    told: Mutex<BTreeMap<PodKey, u64>>,
    sending: Sending<Item>,
    /// The relay's last status of each run it was sent.
    statuses: watch::Sender<BTreeMap<u64, Status>>,
    logged: Mutex<LogLimit<Caused>>,
}

/// One thing the relay is sent, built from the latest records when it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Item {
    Machine,
    Namespace(String),
    Pod(PodKey),
    Complete,
    NamespaceRemoved(String),
    PodRemoved(PodKey),
}

impl outbox::Item for Item {
    fn coalesces(&self) -> bool {
        match self {
            Item::Machine | Item::Namespace(_) | Item::Pod(_) => true,
            Item::Complete | Item::NamespaceRemoved(_) | Item::PodRemoved(_) => false,
        }
    }
}

/// A kind of thing that the relay causes, and that is logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Caused {
    /// A message that does not check.
    Unchecked,
    /// A message to the relay that could not be made, which the relay repeats
    /// by dialing again.
    Unmade,
    /// A connection that failed.
    Connection,
    /// A stream that ended, with no error.
    Ended,
    /// A call that failed, by its code.
    Call(Code),
    /// A list of statuses that was cut short.
    Cut,
    /// Too much left unread.
    Behind,
    /// A relay built with another schema.
    Schema,
}

/// The reason a sync stream with the relay ended.
#[derive(Debug)]
enum StreamError {
    /// A call failed, or the stream broke. The relay's own words for it are
    /// left out.
    Call(Code),
    /// The relay's list of statuses was cut short.
    Cut,
    /// The relay left too much of what it is told unread.
    Behind(Behind),
    /// The relay was built with another schema of the relay API.
    Schema,
}

impl Display for StreamError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Call(code) => write!(formatter, "the relay API failed: {code}"),
            StreamError::Cut => formatter.write_str("the relay's statuses were cut short"),
            StreamError::Behind(behind) => Display::fmt(behind, formatter),
            StreamError::Schema => formatter.write_str(
                "the relay was built with another schema of the relay API than this pamird, and is \
                 told nothing until `pamir install` restarts it",
            ),
        }
    }
}

impl StreamError {
    /// The kind of line that says it. Each reason is limited apart from the
    /// others, so that one does not hide another.
    fn caused(&self) -> Caused {
        match self {
            StreamError::Call(code) => Caused::Call(*code),
            StreamError::Cut => Caused::Cut,
            StreamError::Behind(_) => Caused::Behind,
            StreamError::Schema => Caused::Schema,
        }
    }
}

impl From<tonic::Status> for StreamError {
    fn from(status: tonic::Status) -> StreamError {
        StreamError::Call(status.code())
    }
}

impl From<Behind> for StreamError {
    fn from(behind: Behind) -> StreamError {
        StreamError::Behind(behind)
    }
}

impl From<ListError> for StreamError {
    fn from(error: ListError) -> StreamError {
        match error {
            ListError::Call(status) => status.into(),
            ListError::Cut => StreamError::Cut,
        }
    }
}

impl WorkerRole {
    /// Tells the relay of every run that the records show as running, as
    /// pamird's start does before the relay can dial. A start that finds the
    /// machine restarted leaves it out, since every run died with the machine.
    pub fn tell_relay_of_running_runs(&self) {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        let mut told = lock(&self.shared.relay.told);
        for run in state.runs().values() {
            if run.state() == PodRunState::Running
                && let Some(pod) = state.pod(&run.pod_id)
            {
                told.insert(PodKey::of(pod), run.number);
            }
        }
    }

    /// Tells the relay of a run, whose directories are made. A run told under
    /// its pod's names takes the place of the one before it.
    pub fn tell_relay(&self, run: u64) {
        let snapshot = self.database().snapshot();
        let state = snapshot.state();
        let Some(pod) = state.run(run).and_then(|run| state.pod(&run.pod_id)) else {
            return;
        };
        let key = PodKey::of(pod);
        let earlier = lock(&self.shared.relay.told).insert(key.clone(), run);
        if let Some(earlier) = earlier.filter(|earlier| *earlier != run) {
            self.drop_relay_status(earlier);
        }
        self.shared.relay.sending.push(Item::Pod(key));
    }

    /// Has the relay forget a pod's run, which ended. The run's directories
    /// stay until after this, since the relay unmakes what it made in them. A
    /// later run of the pod stays with the relay.
    pub fn forget_at_relay(&self, pod: &PodKey, run: u64) {
        {
            let mut told = lock(&self.shared.relay.told);
            if told.get(pod) != Some(&run) {
                return;
            }
            told.remove(pod);
        }
        self.drop_relay_status(run);
        self.shared
            .relay
            .sending
            .push(Item::PodRemoved(pod.clone()));
    }

    /// The relay's last status of each run it was sent, by the run's number,
    /// and a wait for the next. A run with no status yet has no entry.
    pub fn relay_statuses(&self) -> watch::Receiver<BTreeMap<u64, Status>> {
        self.shared.relay.statuses.subscribe()
    }

    /// Tells the relay what a stored change means for it.
    pub(crate) fn act_for_relay(&self, effect: &Effect) {
        let sending = &self.shared.relay.sending;
        match effect {
            Effect::WorkerConfigChanged => {
                sending.push(Item::Machine);
            }
            Effect::NamespaceConfigChanged { namespace } => {
                sending.push(Item::Namespace(namespace.clone()));
            }
            Effect::NamespaceConfigDropped { namespace } => {
                sending.push(Item::NamespaceRemoved(namespace.clone()));
            }
            // The pod runner says when a run is sent, and when it is forgotten.
            Effect::PodChanged { .. }
            | Effect::StartRun { .. }
            | Effect::StopRun { .. }
            | Effect::RemovePod { .. }
            | Effect::PodGone { .. }
            | Effect::PodRefused { .. }
            | Effect::RunDue { .. }
            | Effect::RunRemoved { .. }
            | Effect::BlockEmptied { .. }
            | Effect::NamespaceStatusChanged { .. } => {}
        }
    }

    /// Keeps the relay in step on each connection it makes to `listener`, one
    /// at a time. The relay's answer about the published ports goes with the
    /// connection it came on, whether that ended or another took its place: a
    /// relay that is gone binds no port, and one that is new may bind others.
    pub async fn keep_relay(self, listener: UnixListener) {
        hold_one(listener, |connection| {
            let role = self.clone();
            async move {
                role.set_relay_answer(None);
                role.clone().call_relay(connection).await;
                role.set_relay_answer(None);
            }
        })
        .await;
    }

    /// Calls the relay on a connection it made. The connection ends with its
    /// one sync stream, and the relay then dials again. Another stream on the
    /// same connection would leave what the relay did not read of this one in
    /// pamird's memory.
    async fn call_relay(self, connection: UnixStream) {
        let connection = match pamir_grpc_transport::client(connection).await {
            Ok(connection) => connection,
            Err(error) => {
                if let Some(held) = self.log(Caused::Connection) {
                    warn!(held, "the relay's connection failed: {error}");
                }
                return;
            }
        };
        match self.sync_relay(client(connection.clone())).await {
            Err(error @ StreamError::Schema) => {
                if let Some(held) = self.log(Caused::Schema) {
                    warn!(held, "{error}");
                }
                // The connection is kept, since the relay would otherwise dial
                // again for nothing.
                connection.ended().await;
            }
            Err(error @ (StreamError::Call(_) | StreamError::Cut | StreamError::Behind(_))) => {
                if let Some(held) = self.log(error.caused()) {
                    warn!(held, "the sync stream with the relay ended: {error}");
                }
            }
            Ok(()) => {
                if let Some(held) = self.log(Caused::Ended) {
                    warn!(held, "the sync stream with the relay ended");
                }
            }
        }
    }

    /// Runs one sync stream with the relay: everything it should hold, and
    /// then each change, and its statuses, until the stream ends.
    async fn sync_relay(
        &self,
        mut relay: RelayServiceClient<Connection>,
    ) -> Result<(), StreamError> {
        let known = relay
            .get_relay(GetRelayRequest {
                release: self.shared.facts.release.clone(),
                schema_hash: SCHEMA_HASH.to_vec(),
            })
            .await?
            .into_inner();
        if known.schema_hash != SCHEMA_HASH {
            return Err(StreamError::Schema);
        }
        let (requests, outgoing) = mpsc::channel(STREAM_BUFFER);
        let mut incoming = relay
            .sync(ReceiverStream::new(outgoing))
            .await?
            .into_inner();
        let outbox = {
            let snapshot = self.database().snapshot();
            let namespaces = snapshot.state().namespace_configs().keys();
            let told = lock(&self.shared.relay.told);
            // Each namespace goes ahead of its pods.
            self.shared.relay.sending.open(
                [Item::Machine]
                    .into_iter()
                    .chain(namespaces.map(|namespace| Item::Namespace(namespace.clone())))
                    .chain(told.keys().map(|pod| Item::Pod(pod.clone())))
                    .chain([Item::Complete]),
            )
        };
        let reading = async {
            self.take_relay_list(&mut incoming).await?;
            changes(&mut incoming, |response| self.take_relay_response(response)).await?;
            Ok(())
        };
        // Each item is sent as the latest records give it.
        let mut told = Told::new();
        let requests_of = |item: Item| {
            // One snapshot, since the store may publish another at any time.
            let snapshot = self.database().snapshot();
            let state = snapshot.state();
            let needs = match &item {
                Item::Pod(pod) => Some(Item::Namespace(pod.namespace.clone())),
                Item::NamespaceRemoved(namespace) => {
                    told.forget(&Item::Namespace(namespace.clone()));
                    None
                }
                // No other message depends on the machine's.
                Item::Machine | Item::Namespace(_) | Item::Complete | Item::PodRemoved(_) => None,
            };
            told.statements(
                item,
                needs,
                |config| config_version(state, config),
                |item| {
                    self.relay_statement(state, item).unwrap_or_else(|error| {
                        // The control role stores no config and no pod that
                        // this refuses.
                        if let Some(held) = self.log(Caused::Unmade) {
                            error!(held, "no message to the relay is made of {item:?}: {error}");
                        }
                        None
                    })
                },
            )
            .into_iter()
            .map(|statement| SyncRequest {
                statement: Some(statement),
            })
        };
        outbox.keep(&requests, requests_of, reading).await
    }

    /// The statement an item sends, from the records of `state`: none for a
    /// thing that is gone, and none for a removal of a thing that is there
    /// again, which an item behind it says.
    fn relay_statement(
        &self,
        state: &WorkerState,
        item: &Item,
    ) -> Result<Option<Statement>, MessageError> {
        Ok(match item {
            Item::Machine => Some(Statement::Machine((&machine(state)?).into())),
            Item::Namespace(namespace) => match state.namespace_config(namespace) {
                Some(config) => Some(Statement::Namespace((&relay::namespace(config)?).into())),
                None => None,
            },
            Item::Pod(key) => {
                let told = lock(&self.shared.relay.told).get(key).copied();
                let run = told.and_then(|run| state.run(run));
                let known = run.and_then(|run| {
                    Some((state.pod(&run.pod_id)?, run, state.spec(&run.spec_id)?))
                });
                match known {
                    Some((pod, run, spec)) => {
                        let range = &state.machine().applied_address_range;
                        Some(Statement::Pod((&relay::pod(pod, run, spec, range)?).into()))
                    }
                    None => None,
                }
            }
            Item::Complete => Some(Statement::Complete(Complete {})),
            Item::NamespaceRemoved(namespace) => {
                state.namespace_config(namespace).is_none().then(|| {
                    Statement::NamespaceRemoved(NamespaceRemoved {
                        namespace: namespace.clone(),
                    })
                })
            }
            Item::PodRemoved(key) => {
                (!lock(&self.shared.relay.told).contains_key(key)).then(|| {
                    Statement::PodRemoved(PodRemoved {
                        namespace: key.namespace.clone(),
                        name: key.name.clone(),
                    })
                })
            }
        })
    }

    /// Takes the relay's list of statuses, which takes the place of all that
    /// was held of what the relay said. A run that the list does not name has
    /// no status, whatever a relay before this one said of it. A run may be
    /// forgotten before the list ends, and its status then does not count.
    async fn take_relay_list(
        &self,
        incoming: &mut tonic::Streaming<SyncResponse>,
    ) -> Result<(), StreamError> {
        let mut statuses = BTreeMap::new();
        let mut answer = None;
        full_list(incoming, |response| {
            match response.statement {
                Some(sync_response::Statement::Complete(_)) => return ControlFlow::Break(()),
                Some(sync_response::Statement::RunStatus(message)) => {
                    // This bounds what is held of a list that never ends, to a
                    // status for each run that the relay was sent. The list comes
                    // to the same without it, so no test would miss it.
                    if let Some(status) = self.checked(RunStatus::try_from(message))
                        && self.is_told(status.run)
                    {
                        statuses.insert(status.run.number(), status.status);
                    }
                }
                Some(sync_response::Statement::MachineStatus(message)) => {
                    answer = self.answer(message).or(answer.take());
                }
                None => self.nothing_said(),
            }
            ControlFlow::Continue(())
        })
        .await?;
        let told: BTreeSet<u64> = lock(&self.shared.relay.told).values().copied().collect();
        statuses.retain(|run, _| told.contains(run));
        for run in told {
            self.set_relay_failure(run, failure(statuses.get(&run)));
        }
        self.shared.relay.statuses.send_replace(statuses);
        self.set_relay_answer(answer);
        Ok(())
    }

    /// Takes one thing the relay said.
    fn take_relay_response(&self, response: SyncResponse) {
        match response.statement {
            Some(sync_response::Statement::RunStatus(message)) => {
                if let Some(status) = self.checked(RunStatus::try_from(message))
                    && self.is_told(status.run)
                {
                    let run = status.run.number();
                    self.set_relay_failure(run, failure(Some(&status.status)));
                    self.shared.relay.statuses.send_modify(|statuses| {
                        statuses.insert(run, status.status);
                    });
                }
            }
            Some(sync_response::Statement::MachineStatus(message)) => {
                if let Some(answer) = self.answer(message) {
                    self.set_relay_answer(Some(answer));
                }
            }
            Some(sync_response::Statement::Complete(_)) => {}
            None => self.nothing_said(),
        }
    }

    /// An answer of the relay's to the machine, or nothing where it answers an
    /// earlier config, since the latest had yet to reach the relay. The
    /// generation is looked at first, since working out the machine reads the
    /// whole config.
    fn answer(&self, message: MachineStatus) -> Option<RelayAnswer> {
        // One snapshot, since the store may publish another at any time.
        let snapshot = self.database().snapshot();
        let config = snapshot.state().worker_config();
        let generation = config.map_or(0, |config| config.generation);
        if message.generation != generation {
            debug!(
                answered = message.generation,
                generation, "the relay answered an earlier config"
            );
            return None;
        }
        // The control role stores no config that this refuses.
        let machine = machine(snapshot.state()).ok()?;
        let answer = self.checked(MachineAnswer::read(message, &machine))?;
        Some(RelayAnswer {
            generation,
            unbound: answer
                .unbound()
                .iter()
                .map(|port| UnboundPort {
                    address: port.address.to_string(),
                    port: port.port.get().into(),
                    message: port.reason.to_string(),
                })
                .collect(),
        })
    }

    /// A message's value, or nothing for one that does not check, which is
    /// dropped and logged.
    fn checked<T>(&self, value: Result<T, ShapeError>) -> Option<T> {
        value
            .inspect_err(|error| {
                if let Some(held) = self.log(Caused::Unchecked) {
                    warn!(held, "a message from the relay is dropped: {error}");
                }
            })
            .ok()
    }

    /// Drops a statement that says nothing.
    fn nothing_said(&self) {
        self.checked::<()>(Err(ShapeError::Missing { field: "statement" }));
    }

    /// Whether a run is one that the relay was sent. A status of any other is
    /// dropped, and logged at `debug` alone, since a sound relay sends one too,
    /// of a run whose end has yet to reach it.
    fn is_told(&self, run: RunNumber) -> bool {
        let told = lock(&self.shared.relay.told)
            .values()
            .any(|told| RunNumber::new(*told) == run);
        if !told {
            debug!(
                run = run.number(),
                "a status from the relay is dropped, of a run that it was not sent"
            );
        }
        told
    }

    /// Drops the relay's status of a run that it was sent, and is to forget.
    fn drop_relay_status(&self, run: u64) {
        self.shared
            .relay
            .statuses
            .send_modify(|statuses| drop(statuses.remove(&run)));
    }

    /// Whether one more thing of a kind that the relay causes is logged now:
    /// gives how many were held back since the last line.
    fn log(&self, caused: Caused) -> Option<u64> {
        lock(&self.shared.relay.logged).log(caused)
    }
}

/// The version of the namespace's config that an item sends: the id of the
/// namespace, since one made again under its name starts at the first
/// generation, and the config's generation. It is none for any other item.
fn config_version(state: &WorkerState, item: &Item) -> Option<(String, u64)> {
    match item {
        Item::Namespace(namespace) => {
            let config = state.namespace_config(namespace)?;
            Some((config.id.clone(), config.generation))
        }
        Item::Machine
        | Item::Pod(_)
        | Item::Complete
        | Item::NamespaceRemoved(_)
        | Item::PodRemoved(_) => None,
    }
}

/// The machine, for the relay: from the worker's config, or from the defaults
/// where the worker holds none.
fn machine(state: &WorkerState) -> Result<Machine, MessageError> {
    match state.worker_config() {
        Some(config) => relay::machine(config),
        None => relay::machine(&fill_worker_config(&Default::default())),
    }
}

/// The relay's reason for carrying a run no longer, where its status gives
/// one.
fn failure(status: Option<&Status>) -> Option<String> {
    match status {
        Some(Status::Failed(reason)) => Some(reason.to_string()),
        Some(Status::Applied | Status::NetshimReady) | None => None,
    }
}
