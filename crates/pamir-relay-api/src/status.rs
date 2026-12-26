//! The relay's answers: the status of each run, and which of the machine's
//! published ports it could not bind.
//!
//! pamird is root and takes what the relay sent, and the relay is the program
//! no one trusts. So a reason is printable ASCII of a bounded length, and an
//! answer names no port that pamird did not publish. An error of reading either
//! holds none of the relay's text, but for an address and a port that were
//! read.

use std::{
    fmt::{self, Display, Formatter},
    net::Ipv4Addr,
    num::NonZeroU16,
};

use pamir_identifiers::RunNumber;

use crate::{Machine, ShapeError, error, schema, set};

/// The ending [`Reason::lossy`] gives a text it cut short.
const CUT: &str = "...";

/// The relay's reason for not doing what it was asked, in its own words.
/// pamird passes it on as the relay's reason, and not as a reason of its own.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reason(String);

impl Reason {
    /// The most bytes a reason has.
    pub const MAXIMUM_LENGTH: usize = 1024;

    /// Fails if the text is empty, longer than [`Self::MAXIMUM_LENGTH`], or
    /// holds a character that is not printable ASCII.
    pub fn new(text: String) -> Result<Self, ShapeError> {
        if text.is_empty() || text.len() > Self::MAXIMUM_LENGTH || text.chars().any(unfit) {
            return Err(ShapeError::Reason);
        }
        Ok(Self(text))
    }

    /// Makes any text a reason: each character that is not printable ASCII
    /// escaped, as `\u{e9}`, and the whole cut short at
    /// [`Self::MAXIMUM_LENGTH`] bytes, between two characters or escapes, and
    /// ended with `...`. The relay makes every reason it sends this way, a
    /// refusal of what pamird told it among them. Empty text becomes "no reason
    /// was given".
    pub fn lossy(text: &str) -> Self {
        let room = Self::MAXIMUM_LENGTH - CUT.len();
        let mut fitted = String::new();
        let mut cut = 0;
        for character in text.chars() {
            if unfit(character) {
                fitted.extend(character.escape_unicode());
            } else {
                fitted.push(character);
            }
            if fitted.len() <= room {
                cut = fitted.len();
            }
            if fitted.len() > Self::MAXIMUM_LENGTH {
                fitted.truncate(cut);
                fitted.push_str(CUT);
                break;
            }
        }
        if fitted.is_empty() {
            fitted.push_str("no reason was given");
        }
        Self(fitted)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Returns `true` for a character a reason may not hold: any that is not
/// printable ASCII. pamird is root, and passes a reason on to its log and its
/// callers. Outside printable ASCII are the characters that would let the
/// relay start a line of its own, drive a terminal, turn text right to left,
/// or hide text as characters that show as nothing.
fn unfit(character: char) -> bool {
    !(' '..='~').contains(&character)
}

impl Display for Reason {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The state of a run at the relay. It stays the run's status for as long
/// as the run is its pod's current run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Everything the pod's message asks for is in place: its sockets bound,
    /// its upstreams set up, its containers' FIFOs held.
    Applied,
    /// The relay holds a control connection to the pod's netshim. The relay
    /// dials it only once the run is applied, so this says applied too.
    NetshimReady,
    /// The relay could not apply the pod's message, or later stopped carrying
    /// for the run for good.
    Failed(Reason),
}

/// The status of one run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RunStatus {
    pub run: RunNumber,
    pub status: Status,
}

impl From<&RunStatus> for schema::RunStatus {
    fn from(status: &RunStatus) -> Self {
        Self {
            run_number: status.run.number(),
            state: Some(match &status.status {
                Status::Applied => schema::run_status::State::Applied(schema::Applied {}),
                Status::NetshimReady => {
                    schema::run_status::State::NetshimReady(schema::NetshimReady {})
                }
                Status::Failed(reason) => schema::run_status::State::Failed(schema::Failed {
                    reason: reason.0.clone(),
                }),
            }),
        }
    }
}

impl TryFrom<schema::RunStatus> for RunStatus {
    type Error = ShapeError;

    fn try_from(message: schema::RunStatus) -> Result<Self, ShapeError> {
        Ok(Self {
            run: error::run_number(message.run_number)?,
            status: match error::given("state", message.state)? {
                schema::run_status::State::Applied(_) => Status::Applied,
                schema::run_status::State::NetshimReady(_) => Status::NetshimReady,
                schema::run_status::State::Failed(failed) => {
                    Status::Failed(Reason::new(failed.reason)?)
                }
            },
        })
    }
}

/// A published port the relay could not bind.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Unbound {
    pub address: Ipv4Addr,
    pub port: NonZeroU16,
    pub reason: Reason,
}

/// The relay's answer to a [`Machine`]: which of its published ports the relay
/// could not bind. A port it does not name is bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineAnswer {
    generation: u64,
    unbound: Vec<Unbound>,
}

impl MachineAnswer {
    /// The answer to `machine`. Sorts the ports by address and port. Fails if
    /// two have both, or if one is not a port that `machine` publishes.
    pub fn new(machine: &Machine, mut unbound: Vec<Unbound>) -> Result<Self, ShapeError> {
        set::sort(
            &mut unbound,
            "unbound",
            |first, second| (first.address, first.port).cmp(&(second.address, second.port)),
            |port| format!("{}:{}", port.address, port.port),
        )?;
        if unbound
            .iter()
            .any(|port| !machine.publishes(port.address, port.port))
        {
            return Err(ShapeError::Unpublished);
        }
        Ok(Self {
            generation: machine.generation(),
            unbound,
        })
    }

    /// Reads the relay's answer to `asked`, the machine whose generation the
    /// message names. pamird looks at that first, and drops the answer to any
    /// other config, since working out the machine costs more.
    pub fn read(message: schema::MachineStatus, asked: &Machine) -> Result<Self, ShapeError> {
        // One of them is not published, or is there twice. A message has room
        // for far more, which would each be read before that shows.
        if message.unbound.len() > asked.published_ports().len() {
            return Err(ShapeError::Unpublished);
        }
        let unbound = message
            .unbound
            .into_iter()
            .map(|port| {
                Ok(Unbound {
                    address: port.address.parse().map_err(|_| ShapeError::Unread {
                        field: "unbound.address",
                    })?,
                    port: error::port(port.port).ok_or(ShapeError::Unread {
                        field: "unbound.port",
                    })?,
                    reason: Reason::new(port.reason)?,
                })
            })
            .collect::<Result<_, ShapeError>>()?;
        Self::new(asked, unbound)
    }

    pub fn unbound(&self) -> &[Unbound] {
        &self.unbound
    }
}

impl From<&MachineAnswer> for schema::MachineStatus {
    fn from(answer: &MachineAnswer) -> Self {
        Self {
            generation: answer.generation,
            unbound: answer
                .unbound
                .iter()
                .map(|port| schema::UnboundPort {
                    address: port.address.to_string(),
                    port: port.port.get().into(),
                    reason: port.reason.0.clone(),
                })
                .collect(),
        }
    }
}
