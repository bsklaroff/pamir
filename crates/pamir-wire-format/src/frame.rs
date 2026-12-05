//! The frames netshim and the relay exchange. Each frame is four bytes of
//! framing (a version, a kind, and the length of the fields) followed by that
//! kind's fields.
//!
//! A frame is read in two reads, the framing and then the fields, so a reader
//! never takes a byte past it. The two reads fail differently. A reader that
//! cannot read the framing has lost its place in the stream. A reader that
//! cannot read a field has not. See `docs/reference/internals/wire-format.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    net::Ipv4Addr,
    num::{NonZeroU16, NonZeroU32},
    ops::RangeInclusive,
};

use crate::{
    name::{Hostname, HostnameError, NameError, PodName, SocketName},
    two_bytes, write_name,
};

/// The bytes of framing ahead of a frame's fields.
pub const HEADER_LENGTH: usize = 4;

/// The most bytes a frame has, its framing with its fields.
pub const MAXIMUM_LENGTH: usize =
    HEADER_LENGTH + EGRESS_PROXY_LENGTH + 1 + Hostname::MAXIMUM_LENGTH;

const EGRESS_PROXY_LENGTH: usize = 4 + 2;

const FILE_LENGTH: usize = 4 + 4 + 2;

/// A version of the format. A netshim speaks the version it was built with for
/// as long as its pod runs, so a version stays here after a newer one is added.
///
/// A second version stops the tables of kinds from building until they handle
/// it. Each `write` takes a version without matching on it, and each `fields`
/// reader ignores the version of its header, so those have to be checked by
/// hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    One,
}

impl Version {
    /// The version a program built from this crate speaks.
    pub const CURRENT: Self = Self::One;

    /// Returns the byte for this version.
    pub fn number(self) -> u8 {
        match self {
            Self::One => 1,
        }
    }

    /// Returns the version for a byte, if this crate speaks that version.
    pub fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::One),
            _ => None,
        }
    }
}

/// The kinds of frame that open a connection from netshim to the relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetshimOpenKind {
    EgressProxy,
    Upstream,
}

/// The kinds of frame that open a connection from the relay into a pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayOpenKind {
    Listener,
    Control,
}

/// The kinds of frame the relay sends on a control connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayControlKind {
    UpstreamPodsBegin,
    UpstreamPodAdd,
    UpstreamPodRemove,
    UpstreamPodsEnd,
}

/// The kinds of frame netshim sends on a control connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetshimControlKind {
    ListenerBound,
    ListenerUnbound,
    ListenersReported,
    DnsLookupsRefused,
}

/// The kinds of frame in a pod's definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefinitionKind {
    EgressProxy,
    PathListener,
    PortListener,
    UpstreamFile,
    UpstreamFileAtStart,
    UpstreamDirectory,
    End,
}

/// A frame's kind, grouped by who sends it and when. A reader accepts the kinds
/// of one group and refuses the rest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    NetshimOpen(NetshimOpenKind),
    RelayOpen(RelayOpenKind),
    RelayControl(RelayControlKind),
    NetshimControl(NetshimControlKind),
    Definition(DefinitionKind),
}

impl Kind {
    const ALL: [Self; 19] = [
        Self::NetshimOpen(NetshimOpenKind::EgressProxy),
        Self::NetshimOpen(NetshimOpenKind::Upstream),
        Self::RelayOpen(RelayOpenKind::Listener),
        Self::RelayOpen(RelayOpenKind::Control),
        Self::RelayControl(RelayControlKind::UpstreamPodsBegin),
        Self::RelayControl(RelayControlKind::UpstreamPodAdd),
        Self::RelayControl(RelayControlKind::UpstreamPodRemove),
        Self::RelayControl(RelayControlKind::UpstreamPodsEnd),
        Self::NetshimControl(NetshimControlKind::ListenerBound),
        Self::NetshimControl(NetshimControlKind::ListenerUnbound),
        Self::NetshimControl(NetshimControlKind::ListenersReported),
        Self::NetshimControl(NetshimControlKind::DnsLookupsRefused),
        Self::Definition(DefinitionKind::EgressProxy),
        Self::Definition(DefinitionKind::PathListener),
        Self::Definition(DefinitionKind::PortListener),
        Self::Definition(DefinitionKind::UpstreamFile),
        Self::Definition(DefinitionKind::UpstreamFileAtStart),
        Self::Definition(DefinitionKind::UpstreamDirectory),
        Self::Definition(DefinitionKind::End),
    ];

    /// Returns the byte for this kind. The numbers are grouped by who sends the
    /// kind and when, with room left in each group.
    fn number(self, version: Version) -> u8 {
        match version {
            Version::One => match self {
                Self::NetshimOpen(NetshimOpenKind::EgressProxy) => 0x01,
                Self::NetshimOpen(NetshimOpenKind::Upstream) => 0x02,
                Self::RelayOpen(RelayOpenKind::Listener) => 0x10,
                Self::RelayOpen(RelayOpenKind::Control) => 0x11,
                Self::RelayControl(RelayControlKind::UpstreamPodsBegin) => 0x20,
                Self::RelayControl(RelayControlKind::UpstreamPodAdd) => 0x21,
                Self::RelayControl(RelayControlKind::UpstreamPodRemove) => 0x22,
                Self::RelayControl(RelayControlKind::UpstreamPodsEnd) => 0x23,
                Self::NetshimControl(NetshimControlKind::ListenerBound) => 0x30,
                Self::NetshimControl(NetshimControlKind::ListenerUnbound) => 0x31,
                Self::NetshimControl(NetshimControlKind::ListenersReported) => 0x32,
                Self::NetshimControl(NetshimControlKind::DnsLookupsRefused) => 0x33,
                Self::Definition(DefinitionKind::EgressProxy) => 0x40,
                Self::Definition(DefinitionKind::PathListener) => 0x41,
                Self::Definition(DefinitionKind::PortListener) => 0x42,
                Self::Definition(DefinitionKind::UpstreamFile) => 0x43,
                Self::Definition(DefinitionKind::UpstreamFileAtStart) => 0x44,
                Self::Definition(DefinitionKind::UpstreamDirectory) => 0x45,
                Self::Definition(DefinitionKind::End) => 0x4F,
            },
        }
    }

    fn from_number(version: Version, number: u8) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.number(version) == number)
    }

    /// The fewest and the most bytes of fields a frame of this kind has. A name
    /// takes one byte for its length and then its bytes. A name that may be
    /// absent takes the length byte alone.
    fn lengths(self, version: Version) -> RangeInclusive<usize> {
        let socket = 1 + 1..=1 + SocketName::MAXIMUM_LENGTH;
        let pod = 1 + 1..=1 + PodName::MAXIMUM_LENGTH;
        match version {
            Version::One => match self {
                Self::NetshimOpen(NetshimOpenKind::EgressProxy) => {
                    EGRESS_PROXY_LENGTH + 1..=EGRESS_PROXY_LENGTH + 1 + Hostname::MAXIMUM_LENGTH
                }
                Self::NetshimOpen(NetshimOpenKind::Upstream) => {
                    socket.start() + 1..=socket.end() + pod.end()
                }
                Self::RelayOpen(RelayOpenKind::Listener)
                | Self::RelayControl(
                    RelayControlKind::UpstreamPodsBegin | RelayControlKind::UpstreamPodsEnd,
                )
                | Self::NetshimControl(
                    NetshimControlKind::ListenerBound | NetshimControlKind::ListenerUnbound,
                )
                | Self::Definition(DefinitionKind::PathListener) => socket,
                Self::RelayControl(
                    RelayControlKind::UpstreamPodAdd | RelayControlKind::UpstreamPodRemove,
                ) => socket.start() + pod.start()..=socket.end() + pod.end(),
                Self::RelayOpen(RelayOpenKind::Control)
                | Self::NetshimControl(NetshimControlKind::ListenersReported)
                | Self::Definition(DefinitionKind::End) => 0..=0,
                Self::NetshimControl(NetshimControlKind::DnsLookupsRefused)
                | Self::Definition(DefinitionKind::EgressProxy) => 4..=4,
                Self::Definition(DefinitionKind::PortListener) => {
                    socket.start() + 2..=socket.end() + 2
                }
                Self::Definition(
                    DefinitionKind::UpstreamFile
                    | DefinitionKind::UpstreamFileAtStart
                    | DefinitionKind::UpstreamDirectory,
                ) => socket.start() + FILE_LENGTH..=socket.end() + FILE_LENGTH,
            },
        }
    }

    pub(crate) fn netshim_open(self) -> Option<NetshimOpenKind> {
        match self {
            Self::NetshimOpen(kind) => Some(kind),
            Self::RelayOpen(_)
            | Self::RelayControl(_)
            | Self::NetshimControl(_)
            | Self::Definition(_) => None,
        }
    }

    pub(crate) fn relay_open(self) -> Option<RelayOpenKind> {
        match self {
            Self::RelayOpen(kind) => Some(kind),
            Self::NetshimOpen(_)
            | Self::RelayControl(_)
            | Self::NetshimControl(_)
            | Self::Definition(_) => None,
        }
    }

    pub(crate) fn relay_control(self) -> Option<RelayControlKind> {
        match self {
            Self::RelayControl(kind) => Some(kind),
            Self::NetshimOpen(_)
            | Self::RelayOpen(_)
            | Self::NetshimControl(_)
            | Self::Definition(_) => None,
        }
    }

    pub(crate) fn netshim_control(self) -> Option<NetshimControlKind> {
        match self {
            Self::NetshimControl(kind) => Some(kind),
            Self::NetshimOpen(_)
            | Self::RelayOpen(_)
            | Self::RelayControl(_)
            | Self::Definition(_) => None,
        }
    }

    pub(crate) fn definition(self) -> Option<DefinitionKind> {
        match self {
            Self::Definition(kind) => Some(kind),
            Self::NetshimOpen(_)
            | Self::RelayOpen(_)
            | Self::RelayControl(_)
            | Self::NetshimControl(_) => None,
        }
    }
}

/// An error reading a frame's framing. The reader no longer knows where the
/// next frame begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramingError {
    /// This crate does not speak the version.
    Version { number: u8 },
    /// The version has no such kind.
    Kind { number: u8 },
    /// The kind belongs to another group of frames.
    Misplaced { number: u8 },
    /// No frame of that kind has that length.
    Length { number: u8, length: u16 },
}

impl Display for FramingError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version { number } => {
                write!(formatter, "unknown wire format version {number}")
            }
            Self::Kind { number } => {
                write!(formatter, "unknown frame kind {number:#04x}")
            }
            Self::Misplaced { number } => {
                write!(formatter, "frame kind {number:#04x} is not expected here")
            }
            Self::Length { number, length } => write!(
                formatter,
                "frame kind {number:#04x} cannot have {length} bytes of fields"
            ),
        }
    }
}

impl Error for FramingError {}

/// An error reading a frame's fields after its framing was read. The reader
/// still knows where the next frame begins, unless the error is
/// [`FieldError::Length`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldError {
    /// The caller passed a number of bytes other than [`Header::length`]. This
    /// is a mistake in the caller and not in the frame. The caller has lost
    /// its place in the stream.
    Length,
    /// The fields are shorter than the kind needs.
    Short,
    /// Bytes are left after the last field.
    Excess,
    Name(NameError),
    Hostname(HostnameError),
    /// A port or a count is zero.
    Zero,
    /// A file's mode holds more than permission bits.
    Mode,
}

impl Display for FieldError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length => {
                formatter.write_str("the bytes passed are not as many as the framing said")
            }
            Self::Short => formatter.write_str("the frame's fields are too short"),
            Self::Excess => formatter.write_str("the frame has bytes after its last field"),
            Self::Name(error) => Display::fmt(error, formatter),
            Self::Hostname(error) => Display::fmt(error, formatter),
            Self::Zero => formatter.write_str("a port or a count is zero"),
            Self::Mode => formatter.write_str("a file's mode has more than permission bits"),
        }
    }
}

impl Error for FieldError {}

/// A frame's framing, read and checked against one group of kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<GroupKind> {
    version: Version,
    kind: GroupKind,
    length: usize,
}

impl<GroupKind: Copy> Header<GroupKind> {
    pub fn version(&self) -> Version {
        self.version
    }

    pub fn kind(&self) -> GroupKind {
        self.kind
    }

    /// The number of bytes of fields that follow the framing.
    pub fn length(&self) -> usize {
        self.length
    }

    /// Starts reading the fields, after checking that the caller passed as many
    /// bytes as the framing said.
    pub(crate) fn begin<'fields>(
        &self,
        fields: &'fields [u8],
    ) -> Result<Fields<'fields>, FieldError> {
        if fields.len() == self.length {
            Ok(Fields(fields))
        } else {
            Err(FieldError::Length)
        }
    }
}

/// Reads a frame's framing. `select` picks out the kinds of the group being
/// read.
pub(crate) fn header<GroupKind>(
    bytes: [u8; HEADER_LENGTH],
    select: fn(Kind) -> Option<GroupKind>,
) -> Result<Header<GroupKind>, FramingError> {
    let [version, number, high, low] = bytes;
    let version = Version::from_number(version).ok_or(FramingError::Version { number: version })?;
    let kind = Kind::from_number(version, number).ok_or(FramingError::Kind { number })?;
    let group_kind = select(kind).ok_or(FramingError::Misplaced { number })?;
    let length = u16::from_be_bytes([high, low]);
    if !kind.lengths(version).contains(&usize::from(length)) {
        return Err(FramingError::Length { number, length });
    }
    Ok(Header {
        version,
        kind: group_kind,
        length: usize::from(length),
    })
}

/// A frame's fields, read from the front.
pub(crate) struct Fields<'fields>(&'fields [u8]);

impl<'fields> Fields<'fields> {
    fn array<const LENGTH: usize>(&mut self) -> Result<[u8; LENGTH], FieldError> {
        let (array, rest) = self.0.split_first_chunk().ok_or(FieldError::Short)?;
        self.0 = rest;
        Ok(*array)
    }

    /// Reads one byte holding a name's length, and then the name's bytes.
    fn name_bytes(&mut self) -> Result<&'fields [u8], FieldError> {
        let [length] = self.array()?;
        let (name, rest) = self
            .0
            .split_at_checked(usize::from(length))
            .ok_or(FieldError::Short)?;
        self.0 = rest;
        Ok(name)
    }

    pub(crate) fn address(&mut self) -> Result<Ipv4Addr, FieldError> {
        Ok(Ipv4Addr::from(self.array::<4>()?))
    }

    pub(crate) fn port(&mut self) -> Result<NonZeroU16, FieldError> {
        NonZeroU16::new(u16::from_be_bytes(self.array()?)).ok_or(FieldError::Zero)
    }

    pub(crate) fn count(&mut self) -> Result<NonZeroU32, FieldError> {
        NonZeroU32::new(u32::from_be_bytes(self.array()?)).ok_or(FieldError::Zero)
    }

    pub(crate) fn number(&mut self) -> Result<u32, FieldError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(crate) fn short_number(&mut self) -> Result<u16, FieldError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(crate) fn socket(&mut self) -> Result<SocketName, FieldError> {
        SocketName::try_from(self.name_bytes()?).map_err(FieldError::Name)
    }

    fn pod(&mut self) -> Result<PodName, FieldError> {
        PodName::try_from(self.name_bytes()?).map_err(FieldError::Name)
    }

    /// Reads a pod's name, or `None` if its length byte is zero.
    fn pod_if_any(&mut self) -> Result<Option<PodName>, FieldError> {
        let name = self.name_bytes()?;
        if name.is_empty() {
            Ok(None)
        } else {
            PodName::try_from(name).map(Some).map_err(FieldError::Name)
        }
    }

    /// Reads a looked-up name, or `None` if its length byte is zero.
    fn hostname_if_any(&mut self) -> Result<Option<Hostname>, FieldError> {
        let name = self.name_bytes()?;
        if name.is_empty() {
            Ok(None)
        } else {
            Hostname::try_from(name)
                .map(Some)
                .map_err(FieldError::Hostname)
        }
    }

    /// Checks that nothing follows the last field.
    pub(crate) fn end(self) -> Result<(), FieldError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(FieldError::Excess)
        }
    }
}

/// Writes a frame of `kind`. `write_fields` writes its fields.
pub(crate) fn write(
    out: &mut Vec<u8>,
    version: Version,
    kind: Kind,
    write_fields: impl FnOnce(&mut Vec<u8>),
) {
    let mut fields = Vec::new();
    write_fields(&mut fields);
    out.push(version.number());
    out.push(kind.number(version));
    out.extend_from_slice(&two_bytes(fields.len()));
    out.extend_from_slice(&fields);
}

/// The frame netshim sends to open a connection to the relay. It never names
/// the calling pod. The relay knows the pod from the socket that received the
/// connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetshimOpen {
    /// `OpenEgressProxy`: a program in the pod dialed an address, and the
    /// connection is for the pod's egress proxy.
    EgressProxy {
        address: Ipv4Addr,
        /// Port 0 is not a destination. A stamp's reader relies on that to tell
        /// a dialed connection from an upstream's connection.
        port: NonZeroU16,
        /// The name the program looked up, if netshim gave out that address for
        /// a name.
        name: Option<Hostname>,
    },
    /// `OpenUpstream`: a program in the pod opened an upstream's file.
    Upstream {
        upstream: SocketName,
        /// The pod whose file the program opened, if the upstream is a
        /// directory.
        pod: Option<PodName>,
    },
}

impl NetshimOpen {
    /// Reads the framing of netshim's opening frame.
    pub fn header(bytes: [u8; HEADER_LENGTH]) -> Result<Header<NetshimOpenKind>, FramingError> {
        header(bytes, Kind::netshim_open)
    }

    /// Writes the frame after what `out` holds.
    pub fn write(&self, version: Version, out: &mut Vec<u8>) {
        match self {
            Self::EgressProxy {
                address,
                port,
                name,
            } => write(
                out,
                version,
                Kind::NetshimOpen(NetshimOpenKind::EgressProxy),
                |fields| {
                    fields.extend_from_slice(&address.octets());
                    fields.extend_from_slice(&port.get().to_be_bytes());
                    write_name(
                        fields,
                        name.as_ref().map_or("", Hostname::as_str).as_bytes(),
                    );
                },
            ),
            Self::Upstream { upstream, pod } => write(
                out,
                version,
                Kind::NetshimOpen(NetshimOpenKind::Upstream),
                |fields| {
                    write_name(fields, upstream.as_str().as_bytes());
                    write_name(fields, pod.as_ref().map_or("", PodName::as_str).as_bytes());
                },
            ),
        }
    }
}

impl Header<NetshimOpenKind> {
    /// Reads the fields. `fields` must be exactly [`Header::length`] bytes.
    pub fn fields(&self, fields: &[u8]) -> Result<NetshimOpen, FieldError> {
        let mut fields = self.begin(fields)?;
        let frame = match self.kind {
            NetshimOpenKind::EgressProxy => NetshimOpen::EgressProxy {
                address: fields.address()?,
                port: fields.port()?,
                name: fields.hostname_if_any()?,
            },
            NetshimOpenKind::Upstream => NetshimOpen::Upstream {
                upstream: fields.socket()?,
                pod: fields.pod_if_any()?,
            },
        };
        fields.end()?;
        Ok(frame)
    }
}

/// The frame the relay sends to open a connection into a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayOpen {
    /// `OpenListener`: the connection is for one of the pod's listeners. A
    /// stamp may follow this frame. netshim passes it on without reading it.
    Listener { listener: SocketName },
    /// `OpenControl`: the connection is the control connection.
    Control,
}

impl RelayOpen {
    /// Reads the framing of the relay's opening frame.
    pub fn header(bytes: [u8; HEADER_LENGTH]) -> Result<Header<RelayOpenKind>, FramingError> {
        header(bytes, Kind::relay_open)
    }

    /// Writes the frame after what `out` holds.
    pub fn write(&self, version: Version, out: &mut Vec<u8>) {
        match self {
            Self::Listener { listener } => write(
                out,
                version,
                Kind::RelayOpen(RelayOpenKind::Listener),
                |fields| write_name(fields, listener.as_str().as_bytes()),
            ),
            Self::Control => write(
                out,
                version,
                Kind::RelayOpen(RelayOpenKind::Control),
                |_| {},
            ),
        }
    }
}

impl Header<RelayOpenKind> {
    /// Reads the fields. `fields` must be exactly [`Header::length`] bytes.
    pub fn fields(&self, fields: &[u8]) -> Result<RelayOpen, FieldError> {
        let mut fields = self.begin(fields)?;
        let frame = match self.kind {
            RelayOpenKind::Listener => RelayOpen::Listener {
                listener: fields.socket()?,
            },
            RelayOpenKind::Control => RelayOpen::Control,
        };
        fields.end()?;
        Ok(frame)
    }
}

/// A message the relay sends netshim on a control connection. Together these
/// list the pods behind each upstream. A whole list is sent as one message per
/// pod, between a begin and an end, so that no message grows with the
/// namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayControl {
    /// `UpstreamPodsBegin`: starts a whole list. The pods added before the
    /// matching end are all the pods behind the upstream.
    UpstreamPodsBegin { upstream: SocketName },
    /// `UpstreamPodAdd`: the upstream leads to this pod.
    UpstreamPodAdd { upstream: SocketName, pod: PodName },
    /// `UpstreamPodRemove`: the upstream no longer leads to this pod.
    UpstreamPodRemove { upstream: SocketName, pod: PodName },
    /// `UpstreamPodsEnd`: ends a whole list. netshim drops every pod that was
    /// not added since the begin.
    UpstreamPodsEnd { upstream: SocketName },
}

impl RelayControl {
    /// Reads the framing of a control message from the relay.
    pub fn header(bytes: [u8; HEADER_LENGTH]) -> Result<Header<RelayControlKind>, FramingError> {
        header(bytes, Kind::relay_control)
    }

    /// Writes the frame after what `out` holds.
    pub fn write(&self, version: Version, out: &mut Vec<u8>) {
        let (kind, upstream, pod) = match self {
            Self::UpstreamPodsBegin { upstream } => {
                (RelayControlKind::UpstreamPodsBegin, upstream, None)
            }
            Self::UpstreamPodAdd { upstream, pod } => {
                (RelayControlKind::UpstreamPodAdd, upstream, Some(pod))
            }
            Self::UpstreamPodRemove { upstream, pod } => {
                (RelayControlKind::UpstreamPodRemove, upstream, Some(pod))
            }
            Self::UpstreamPodsEnd { upstream } => {
                (RelayControlKind::UpstreamPodsEnd, upstream, None)
            }
        };
        write(out, version, Kind::RelayControl(kind), |fields| {
            write_name(fields, upstream.as_str().as_bytes());
            if let Some(pod) = pod {
                write_name(fields, pod.as_str().as_bytes());
            }
        });
    }
}

impl Header<RelayControlKind> {
    /// Reads the fields. `fields` must be exactly [`Header::length`] bytes.
    pub fn fields(&self, fields: &[u8]) -> Result<RelayControl, FieldError> {
        let mut fields = self.begin(fields)?;
        let upstream = fields.socket()?;
        let frame = match self.kind {
            RelayControlKind::UpstreamPodsBegin => RelayControl::UpstreamPodsBegin { upstream },
            RelayControlKind::UpstreamPodAdd => RelayControl::UpstreamPodAdd {
                upstream,
                pod: fields.pod()?,
            },
            RelayControlKind::UpstreamPodRemove => RelayControl::UpstreamPodRemove {
                upstream,
                pod: fields.pod()?,
            },
            RelayControlKind::UpstreamPodsEnd => RelayControl::UpstreamPodsEnd { upstream },
        };
        fields.end()?;
        Ok(frame)
    }
}

/// A message netshim sends the relay on a control connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetshimControl {
    /// `ListenerBound`: a program in the pod has bound a path listener's
    /// file.
    ListenerBound { listener: SocketName },
    /// `ListenerUnbound`: a path listener's file has gone.
    ListenerUnbound { listener: SocketName },
    /// `ListenersReported`: every listener bound when the connection was
    /// made has been reported.
    ListenersReported,
    /// `DnsLookupsRefused`: netshim refused this many lookups since its last
    /// such message.
    DnsLookupsRefused { count: NonZeroU32 },
}

impl NetshimControl {
    /// Reads the framing of a control message from netshim.
    pub fn header(bytes: [u8; HEADER_LENGTH]) -> Result<Header<NetshimControlKind>, FramingError> {
        header(bytes, Kind::netshim_control)
    }

    /// Writes the frame after what `out` holds.
    pub fn write(&self, version: Version, out: &mut Vec<u8>) {
        match self {
            Self::ListenerBound { listener } => write(
                out,
                version,
                Kind::NetshimControl(NetshimControlKind::ListenerBound),
                |fields| write_name(fields, listener.as_str().as_bytes()),
            ),
            Self::ListenerUnbound { listener } => write(
                out,
                version,
                Kind::NetshimControl(NetshimControlKind::ListenerUnbound),
                |fields| write_name(fields, listener.as_str().as_bytes()),
            ),
            Self::ListenersReported => write(
                out,
                version,
                Kind::NetshimControl(NetshimControlKind::ListenersReported),
                |_| {},
            ),
            Self::DnsLookupsRefused { count } => write(
                out,
                version,
                Kind::NetshimControl(NetshimControlKind::DnsLookupsRefused),
                |fields| fields.extend_from_slice(&count.get().to_be_bytes()),
            ),
        }
    }
}

impl Header<NetshimControlKind> {
    /// Reads the fields. `fields` must be exactly [`Header::length`] bytes.
    pub fn fields(&self, fields: &[u8]) -> Result<NetshimControl, FieldError> {
        let mut fields = self.begin(fields)?;
        let frame = match self.kind {
            NetshimControlKind::ListenerBound => NetshimControl::ListenerBound {
                listener: fields.socket()?,
            },
            NetshimControlKind::ListenerUnbound => NetshimControl::ListenerUnbound {
                listener: fields.socket()?,
            },
            NetshimControlKind::ListenersReported => NetshimControl::ListenersReported,
            NetshimControlKind::DnsLookupsRefused => NetshimControl::DnsLookupsRefused {
                count: fields.count()?,
            },
        };
        fields.end()?;
        Ok(frame)
    }
}
