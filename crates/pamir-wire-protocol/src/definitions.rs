//! A pod's definitions: whether the pod has an egress proxy, and the pod's
//! listeners and upstreams.
//!
//! pamird writes the definitions for the pod's netshim as one file, before
//! netshim starts. The file is a series of frames, of kinds the [`frame`] module
//! keeps for it.
//! The definitions come from pamird and not from the relay, so the relay cannot
//! make a netshim dial a port that its pod did not declare. See
//! `docs/reference/internals/wire-protocol.md`.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    num::{NonZeroU16, NonZeroU32},
};

use pamir_identifiers::SocketName;

use crate::{
    frame::{self, DefinitionKind, FieldError, HEADER_LENGTH, HeaderError, Kind, Version},
    write_name,
};

/// The egress proxy that receives the connections a pod's programs dial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressProxy {
    pub name_limit: NonZeroU32,
}

/// A socket where a program in the pod listens. The relay delivers connections
/// to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub name: SocketName,
    pub form: ListenerForm,
}

/// The form of a listener: a path or a port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerForm {
    /// The program binds a file in `/run/pod`, and netshim watches for that
    /// file.
    Path,
    /// The program listens on a loopback port, and netshim dials it.
    Port(NonZeroU16),
}

/// A socket outside the pod. The pod's programs reach it through a file netshim
/// keeps in `/run/pod`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    pub name: SocketName,
    pub shape: UpstreamShape,
    /// The user id that owns each file netshim binds for it, as numbered inside
    /// the pod.
    pub owner: u32,
    pub group: u32,
    pub mode: Mode,
}

/// The shape of an upstream in `/run/pod`: one file or a directory of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamShape {
    /// One file. It exists while the relay names a pod for the upstream.
    File,
    /// One file that exists from netshim's start. It leads to one of the
    /// namespace's own sockets.
    FileAtStart,
    /// A directory that holds one file for each pod the relay names.
    Directory,
}

/// A file's permission bits. No other bits of a mode are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode(u16);

impl Mode {
    /// Returns `None` if the bits hold more than permissions.
    pub fn new(bits: u16) -> Option<Self> {
        (bits <= 0o777).then_some(Self(bits))
    }

    pub fn bits(self) -> u16 {
        self.0
    }
}

/// A pod's definitions. No two of its listeners and upstreams share a
/// name, since they share `/run/pod`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definitions {
    egress_proxy: Option<EgressProxy>,
    listeners: Vec<Listener>,
    upstreams: Vec<Upstream>,
}

/// An error reading or building a pod's definitions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefinitionsError {
    /// A frame's header could not be read.
    Header { frame: usize, error: HeaderError },
    /// A frame's fields could not be read.
    Field { frame: usize, error: FieldError },
    /// The file ends part way through a frame.
    Cut { frame: usize },
    /// A second frame says the pod has an egress proxy.
    SecondEgressProxy { frame: usize },
    /// Two of the listeners and upstreams have one name.
    Duplicate { name: SocketName },
    /// Bytes follow the frame that ends the file.
    AfterEnd,
    /// The file has no frame that ends it, so it was cut short.
    NoEnd,
}

impl Display for DefinitionsError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header { frame, error } => write!(formatter, "frame {frame}: {error}"),
            Self::Field { frame, error } => write!(formatter, "frame {frame}: {error}"),
            Self::Cut { frame } => write!(formatter, "the file ends within frame {frame}"),
            Self::SecondEgressProxy { frame } => {
                write!(formatter, "frame {frame} is a second egress proxy")
            }
            Self::Duplicate { name } => write!(
                formatter,
                "two of the listeners and upstreams are named {name}"
            ),
            Self::AfterEnd => formatter.write_str("the file has bytes after its last frame"),
            Self::NoEnd => formatter.write_str("the file is missing its last frame"),
        }
    }
}

impl Error for DefinitionsError {}

impl Definitions {
    /// The file's name in a pod's netshim directory.
    pub const FILE_NAME: &str = "definitions";

    /// Fails if two of the listeners and upstreams share a name.
    pub fn new(
        egress_proxy: Option<EgressProxy>,
        listeners: Vec<Listener>,
        upstreams: Vec<Upstream>,
    ) -> Result<Self, DefinitionsError> {
        let mut names: Vec<&SocketName> = listeners
            .iter()
            .map(|listener| &listener.name)
            .chain(upstreams.iter().map(|upstream| &upstream.name))
            .collect();
        names.sort();
        let duplicate = names.windows(2).find_map(|pair| match pair {
            [first, second] if first == second => Some(*first),
            _ => None,
        });
        if let Some(name) = duplicate {
            return Err(DefinitionsError::Duplicate { name: name.clone() });
        }
        Ok(Self {
            egress_proxy,
            listeners,
            upstreams,
        })
    }

    pub fn egress_proxy(&self) -> Option<EgressProxy> {
        self.egress_proxy
    }

    pub fn listeners(&self) -> &[Listener] {
        &self.listeners
    }

    pub fn upstreams(&self) -> &[Upstream] {
        &self.upstreams
    }

    /// Reads a whole file of definitions.
    ///
    /// It allocates in proportion to `bytes`, so the caller bounds the size of
    /// the file it reads.
    pub fn read(mut bytes: &[u8]) -> Result<Self, DefinitionsError> {
        let mut egress_proxy = None;
        let mut listeners = Vec::new();
        let mut upstreams = Vec::new();
        for index in 0.. {
            if bytes.is_empty() {
                return Err(DefinitionsError::NoEnd);
            }
            let (header_bytes, rest) = bytes
                .split_first_chunk::<HEADER_LENGTH>()
                .ok_or(DefinitionsError::Cut { frame: index })?;
            let header = frame::header(*header_bytes, Kind::definition).map_err(|error| {
                DefinitionsError::Header {
                    frame: index,
                    error,
                }
            })?;
            // A second version needs a check here that every frame has the
            // first frame's version. This match stops building until that is
            // handled.
            match header.version() {
                Version::One => {}
            }
            let (fields, rest) = rest
                .split_at_checked(header.length())
                .ok_or(DefinitionsError::Cut { frame: index })?;
            bytes = rest;
            let field = |error| DefinitionsError::Field {
                frame: index,
                error,
            };
            let mut fields = header.begin(fields).map_err(field)?;
            match header.kind() {
                DefinitionKind::EgressProxy => {
                    let name_limit = fields.count().map_err(field)?;
                    if egress_proxy.replace(EgressProxy { name_limit }).is_some() {
                        return Err(DefinitionsError::SecondEgressProxy { frame: index });
                    }
                }
                DefinitionKind::PathListener => listeners.push(Listener {
                    name: fields.socket().map_err(field)?,
                    form: ListenerForm::Path,
                }),
                DefinitionKind::PortListener => listeners.push(Listener {
                    name: fields.socket().map_err(field)?,
                    form: ListenerForm::Port(fields.port().map_err(field)?),
                }),
                DefinitionKind::UpstreamFile => {
                    upstreams.push(upstream(&mut fields, UpstreamShape::File).map_err(field)?);
                }
                DefinitionKind::UpstreamFileAtStart => upstreams
                    .push(upstream(&mut fields, UpstreamShape::FileAtStart).map_err(field)?),
                DefinitionKind::UpstreamDirectory => {
                    upstreams.push(upstream(&mut fields, UpstreamShape::Directory).map_err(field)?)
                }
                DefinitionKind::End => {
                    fields.end().map_err(field)?;
                    if !bytes.is_empty() {
                        return Err(DefinitionsError::AfterEnd);
                    }
                    break;
                }
            }
            fields.end().map_err(field)?;
        }
        Self::new(egress_proxy, listeners, upstreams)
    }

    /// Writes the file after what `out` holds.
    pub fn write(&self, version: Version, out: &mut Vec<u8>) {
        if let Some(egress_proxy) = self.egress_proxy {
            frame::write(
                out,
                version,
                Kind::Definition(DefinitionKind::EgressProxy),
                |fields| {
                    fields.extend_from_slice(&egress_proxy.name_limit.get().to_be_bytes());
                },
            );
        }
        for listener in &self.listeners {
            let kind = match listener.form {
                ListenerForm::Path => DefinitionKind::PathListener,
                ListenerForm::Port(_) => DefinitionKind::PortListener,
            };
            frame::write(out, version, Kind::Definition(kind), |fields| {
                write_name(fields, listener.name.as_str().as_bytes());
                match listener.form {
                    ListenerForm::Path => {}
                    ListenerForm::Port(port) => {
                        fields.extend_from_slice(&port.get().to_be_bytes());
                    }
                }
            });
        }
        for upstream in &self.upstreams {
            let kind = match upstream.shape {
                UpstreamShape::File => DefinitionKind::UpstreamFile,
                UpstreamShape::FileAtStart => DefinitionKind::UpstreamFileAtStart,
                UpstreamShape::Directory => DefinitionKind::UpstreamDirectory,
            };
            frame::write(out, version, Kind::Definition(kind), |fields| {
                write_name(fields, upstream.name.as_str().as_bytes());
                fields.extend_from_slice(&upstream.owner.to_be_bytes());
                fields.extend_from_slice(&upstream.group.to_be_bytes());
                fields.extend_from_slice(&upstream.mode.bits().to_be_bytes());
            });
        }
        frame::write(out, version, Kind::Definition(DefinitionKind::End), |_| {});
    }
}

fn upstream(fields: &mut frame::Fields<'_>, shape: UpstreamShape) -> Result<Upstream, FieldError> {
    Ok(Upstream {
        name: fields.socket()?,
        shape,
        owner: fields.number()?,
        group: fields.number()?,
        mode: Mode::new(fields.short_number()?).ok_or(FieldError::Mode)?,
    })
}
