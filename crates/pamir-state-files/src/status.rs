//! The statuses the relay writes back under `/run/pamir/relay-status`: one
//! for each run of a pod, and one for the machine.
//!
//! pamird is root and reads what the relay wrote, and the relay is the
//! program no one trusts. So a status is read as data of a bounded size, its
//! reasons are printable ASCII, and the machine's status answers for no port
//! pamird did not publish.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    net::Ipv4Addr,
    num::NonZeroU16,
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    FileNameError, RELAY_VERSION, ReadError, Run, ShapeError, WriteError,
    error::{REASON_LENGTH, fit, refused, unfit},
    file_name, json, relay, set,
};

/// The name of a file in the relay's status directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Name {
    /// The status of a run of a pod, `pod.<namespace>.<pod>.<run_number>.json`.
    Pod(Run),
    /// The status of the machine's file, `machine.json`.
    Machine,
}

impl TryFrom<&[u8]> for Name {
    type Error = FileNameError;

    fn try_from(bytes: &[u8]) -> Result<Self, FileNameError> {
        match file_name::parts(bytes)?.as_slice() {
            [b"pod", namespace, pod, number] => Ok(Self::Pod(Run {
                namespace: file_name::namespace(namespace)?,
                pod: file_name::pod(pod)?,
                number: file_name::run_number(number)?,
            })),
            [b"machine"] => Ok(Self::Machine),
            [b"pod" | b"machine", ..] => Err(FileNameError::Count),
            _ => Err(FileNameError::Kind),
        }
    }
}

impl FromStr for Name {
    type Err = FileNameError;

    fn from_str(text: &str) -> Result<Self, FileNameError> {
        Self::try_from(text.as_bytes())
    }
}

impl Display for Name {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pod(run) => {
                file_name::join(formatter, &[&"pod", &run.namespace, &run.pod, &run.number])
            }
            Self::Machine => file_name::join(formatter, &[&"machine"]),
        }
    }
}

/// The relay's reason for not doing what a file asked of it, in its own words.
/// pamird passes it on as the relay's reason, and not as a reason of its own.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reason(String);

impl Reason {
    /// The most bytes a reason has.
    pub const MAXIMUM_LENGTH: usize = REASON_LENGTH;

    /// Fails if the text is empty, longer than [`Self::MAXIMUM_LENGTH`], or
    /// holds a character that is not printable ASCII. Outside printable ASCII
    /// are the characters that would let the relay start a line of its own in
    /// root's log, drive a terminal, turn text right to left, or hide text.
    pub fn new(text: String) -> Result<Self, ShapeError> {
        if text.is_empty() || text.len() > Self::MAXIMUM_LENGTH || text.chars().any(unfit) {
            return Err(ShapeError::Reason);
        }
        Ok(Self(text))
    }

    /// Makes any text a reason: each character that is not printable ASCII
    /// escaped, as `\u{e9}`, and the whole cut short at
    /// [`Self::MAXIMUM_LENGTH`] bytes. The relay's own errors become a status's
    /// reason this way, and so does a refusal of a pod's file. A
    /// [`ReadError`] this crate returns prints as a reason already, so this
    /// gives its text unchanged. Empty text becomes "no reason was given".
    pub fn lossy(text: &str) -> Self {
        let fitted = fit(text, Self::MAXIMUM_LENGTH);
        if fitted.is_empty() {
            Self("no reason was given".to_owned())
        } else {
            Self(fitted)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for Reason {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The status of a run of a pod: what the relay has done with the pod's file.
/// It stays the pod's status for as long as the run is the pod's current run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    /// Everything the pod's file asks for is in place: its sockets bound, its
    /// upstreams set up, its containers' FIFOs held.
    Applied,
    /// The relay holds a control connection to the pod's netshim. The relay
    /// dials it only once the pod's file is applied, so this says applied too.
    NetshimReady,
    /// The relay could not apply the pod's file, or later stopped carrying
    /// for the pod for good.
    Failed(Reason),
}

impl Status {
    /// The most bytes a run's status has.
    pub const MAXIMUM_LENGTH: usize = 4096;

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    pub fn read(bytes: &[u8]) -> Result<Self, ReadError> {
        json::read(
            bytes,
            RELAY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: StatusJson| match (file.state, file.reason) {
                (StateJson::Applied, None) => Ok(Self::Applied),
                (StateJson::NetshimReady, None) => Ok(Self::NetshimReady),
                (StateJson::Failed, Some(reason)) => {
                    Ok(Self::Failed(Reason::new(reason).map_err(refused)?))
                }
                (StateJson::Failed, None) => Err(refused("a status that says failed says why")),
                (StateJson::Applied | StateJson::NetshimReady, Some(_)) => {
                    Err(refused("only a status that says failed has a reason"))
                }
            },
            Self::json,
        )
    }

    fn json(&self) -> StatusJson {
        let (state, reason) = match self {
            Self::Applied => (StateJson::Applied, None),
            Self::NetshimReady => (StateJson::NetshimReady, None),
            Self::Failed(reason) => (StateJson::Failed, Some(reason.0.clone())),
        };
        StatusJson {
            version: RELAY_VERSION,
            state,
            reason,
        }
    }
}

/// A published port the relay could not bind.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Unbound {
    pub address: Ipv4Addr,
    pub port: NonZeroU16,
    pub reason: Reason,
}

/// The SHA-256 digest of a machine's file, as `sha256:` and 64 lowercase
/// hexadecimal digits. pamird writes the file in one sequence of bytes, so
/// pamird and the relay each work out the same digest from the bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MachineDigest(Box<str>);

impl MachineDigest {
    /// The digest of a machine's file.
    pub fn of(bytes: &[u8]) -> Self {
        let hexadecimal: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(format!("sha256:{hexadecimal}").into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for MachineDigest {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The text is not a machine's digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineDigestError;

impl Display for MachineDigestError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a machine's digest is `sha256:` and 64 lowercase hexadecimal digits")
    }
}

impl Error for MachineDigestError {}

impl FromStr for MachineDigest {
    type Err = MachineDigestError;

    fn from_str(text: &str) -> Result<Self, MachineDigestError> {
        let hexadecimal = text.strip_prefix("sha256:").ok_or(MachineDigestError)?;
        let digits =
            |character: char| character.is_ascii_digit() || ('a'..='f').contains(&character);
        if hexadecimal.len() != 64 || !hexadecimal.chars().all(digits) {
            return Err(MachineDigestError);
        }
        Ok(Self(text.into()))
    }
}

/// The status of the machine's file: which of its published ports the relay
/// could not bind. A port it does not list is bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    machine_digest: MachineDigest,
    unbound: Vec<Unbound>,
}

impl Machine {
    /// The most bytes the machine's status has, as many as the machine's file
    /// it answers.
    ///
    /// The answer to the fullest machine's file, with every port failed, fits
    /// only while each reason is short, about 60 bytes. A full file whose
    /// every port fails with a long reason has an answer too long to write.
    /// That is an accepted risk: a machine publishes few ports, and the relay
    /// keeps its reasons for them short.
    pub const MAXIMUM_LENGTH: usize = relay::Machine::MAXIMUM_LENGTH;

    /// Sorts the ports by address and port. Fails if two have both.
    pub fn new(
        machine_digest: MachineDigest,
        mut unbound: Vec<Unbound>,
    ) -> Result<Self, ShapeError> {
        set::sort(
            &mut unbound,
            "unbound",
            |first, second| (first.address, first.port).cmp(&(second.address, second.port)),
            |port| format!("{}:{}", port.address, port.port),
        )?;
        Ok(Self {
            machine_digest,
            unbound,
        })
    }

    /// The digest of the machine's file this answers. pamird goes by it, so
    /// that it does not take the answer to another file for the answer to the
    /// one it wrote.
    pub fn machine_digest(&self) -> &MachineDigest {
        &self.machine_digest
    }

    pub fn unbound(&self) -> &[Unbound] {
        &self.unbound
    }

    pub fn write(&self) -> Result<Vec<u8>, WriteError> {
        json::write(&self.json(), Self::MAXIMUM_LENGTH)
    }

    /// Reads the answer to `asked`, the machine's file pamird wrote last.
    ///
    /// An answer with the digest of another file is the answer to that file,
    /// and not yet the answer to `asked`. It gives `None`, so no port the relay
    /// names reaches a caller unchecked. An answer to `asked` that names a port
    /// `asked` does not publish is refused. Each port is looked up among the
    /// ports of `asked`, and a writer keeps those sorted.
    pub fn read(bytes: &[u8], asked: &relay::Machine) -> Result<Option<Self>, ReadError> {
        let read = json::read(
            bytes,
            RELAY_VERSION,
            Self::MAXIMUM_LENGTH,
            |file: MachineJson| {
                let unbound = file
                    .unbound
                    .into_iter()
                    .map(|port| {
                        Ok(Unbound {
                            address: port.address,
                            port: port.port,
                            reason: Reason::new(port.reason)?,
                        })
                    })
                    .collect::<Result<Vec<_>, ShapeError>>()
                    .map_err(refused)?;
                Self::new(
                    json::parse("machine_digest", &file.machine_digest)?,
                    unbound,
                )
                .map_err(refused)
            },
            Self::json,
        )?;
        // A file that cannot be written was never written, and nothing answers
        // it.
        let Ok(written) = asked.write() else {
            return Ok(None);
        };
        if read.machine_digest != MachineDigest::of(&written) {
            return Ok(None);
        }
        let unasked = read.unbound.iter().find(|unbound| {
            asked
                .host_ports()
                .binary_search_by(|port| {
                    (port.address, port.port).cmp(&(unbound.address, unbound.port))
                })
                .is_err()
        });
        if let Some(unbound) = unasked {
            return Err(refused(format!(
                "the status answers for {}:{}, and the machine's file does not publish that port",
                unbound.address, unbound.port
            )));
        }
        Ok(Some(read))
    }

    fn json(&self) -> MachineJson {
        MachineJson {
            version: RELAY_VERSION,
            machine_digest: self.machine_digest.to_string(),
            unbound: self
                .unbound
                .iter()
                .map(|port| UnboundJson {
                    address: port.address,
                    port: port.port,
                    reason: port.reason.0.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StateJson {
    Applied,
    NetshimReady,
    Failed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusJson {
    version: u32,
    state: StateJson,
    #[serde(deserialize_with = "crate::json::required")]
    reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnboundJson {
    address: Ipv4Addr,
    port: NonZeroU16,
    reason: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineJson {
    version: u32,
    machine_digest: String,
    unbound: Vec<UnboundJson>,
}
