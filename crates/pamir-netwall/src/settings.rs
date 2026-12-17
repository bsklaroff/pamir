//! pamird's settings for the node. Install chooses them on the machine and
//! writes them to `/etc/pamir/pamird.conf`, and pamird reads them at every
//! start. The file holds nothing else, so a change to it is a change that
//! pamird takes only at a restart.

use std::{
    error::Error,
    fmt::{self, Display, Formatter, Write},
    ops::RangeInclusive,
    str::FromStr,
};

use crate::{Range, RangeError};

/// Where the settings are, from the root of the host's files.
pub const SETTINGS_PATH: &str = "etc/pamir/pamird.conf";

/// The uplinks' value that means every device of a default route, as
/// iproute2 names the default route. Linux refuses a device named `default`,
/// so no list of names reads as it.
const DEFAULT_ROUTES: &str = "default";

/// The host ids in a block of an [`IdRange`].
const ID_BLOCK: u32 = 65_536;

/// pamird's settings for the node. Each depends on the machine, so install
/// chooses it there, and no other node shares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The range that holds the netwall's addresses and every `internet`
    /// pod's address.
    pub range: Range,
    /// The devices through which a pod's packets may leave the host.
    pub uplinks: Uplinks,
    /// The host's user and group ids into which the pods' ids map. It is
    /// unset where the file names no id range, and pamird then uses
    /// [`IdRange::DEFAULT`].
    pub id_range: Option<IdRange>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            range: Range::DEFAULT,
            uplinks: Uplinks::DefaultRoutes,
            id_range: None,
        }
    }
}

impl Settings {
    /// The id range in force: the file's, or the default where it names
    /// none.
    pub fn id_range_in_force(&self) -> IdRange {
        self.id_range.unwrap_or(IdRange::DEFAULT)
    }

    /// The settings as the file's text, every key written out so that a
    /// person reading the file sees each value in force.
    pub fn to_text(&self) -> String {
        let mut text = String::from(
            "# pamird's settings for this node. `pamir install` writes them and keeps\n\
             # them during every upgrade. pamird reads them when it starts.\n",
        );
        let _ = writeln!(text, "range = {}", self.range);
        let _ = writeln!(text, "uplinks = {}", self.uplinks);
        let _ = writeln!(text, "id_range = {}", self.id_range_in_force());
        text
    }
}

/// Reads the file's `key = value` lines. A line that begins with `#` and a
/// blank line are skipped. Every key is known, and given at most once: a
/// misspelt key would otherwise become a default that no one chose.
impl FromStr for Settings {
    type Err = SettingsError;

    fn from_str(text: &str) -> Result<Settings, SettingsError> {
        let mut settings = Settings::default();
        let mut seen = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let refuse = |kind| SettingsError::Line { number, kind };
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| refuse(LineError::NoEquals))?;
            let (key, value) = (key.trim(), value.trim());
            if seen.contains(&key) {
                return Err(refuse(LineError::Twice(key.to_owned())));
            }
            match key {
                "range" => {
                    settings.range = value
                        .parse()
                        .map_err(|error| refuse(LineError::Range(error)))?;
                }
                "uplinks" => settings.uplinks = value.parse().map_err(refuse)?,
                "id_range" => settings.id_range = Some(value.parse().map_err(refuse)?),
                _ => return Err(refuse(LineError::Unknown(key.to_owned()))),
            }
            seen.push(key);
        }
        Ok(settings)
    }
}

/// The devices through which a pod's packets may leave the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Uplinks {
    /// Every device by which a default route leaves, in any table. Pods then go
    /// where the host goes, a VPN's tunnel included.
    DefaultRoutes,
    /// These devices alone, sorted by name, so that two lists of the same
    /// devices are equal. A tunnel is then never an uplink.
    Named(Vec<DeviceName>),
}

impl Display for Uplinks {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Uplinks::DefaultRoutes => formatter.write_str(DEFAULT_ROUTES),
            Uplinks::Named(names) => {
                for (index, name) in names.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    formatter.write_str(&name.0)?;
                }
                Ok(())
            }
        }
    }
}

impl FromStr for Uplinks {
    type Err = LineError;

    fn from_str(text: &str) -> Result<Uplinks, LineError> {
        let text = text.trim();
        if text == DEFAULT_ROUTES {
            return Ok(Uplinks::DefaultRoutes);
        }
        let mut names = Vec::new();
        for name in text.split(',') {
            let name = name.trim().parse::<DeviceName>()?;
            if names.contains(&name) {
                return Err(LineError::DeviceTwice(name.0));
            }
            names.push(name);
        }
        names.sort();
        Ok(Uplinks::Named(names))
    }
}

/// The host's user and group ids into which the pods' ids map. The host's ids
/// divide into blocks of 65,536, numbered from 0, and block `n` begins at the
/// id `n * 65536`. The pods of a namespace map their ids into one block, so
/// the range is a run of whole blocks. Its text is the first and the last id,
/// in decimal, joined by `-`. It holds neither 0, root's id, nor 4294967295,
/// the id that means no id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdRange {
    first: u32,
    last: u32,
}

impl IdRange {
    /// The id range a node has unless its settings name another: 256 blocks,
    /// far above the ids that distributions give accounts and subordinate
    /// ranges. SSSD gives the users of a directory service, such as Active
    /// Directory, ids up to 2000199999 by default. No file that install reads
    /// names those ids, so the default range is above them too.
    pub const DEFAULT: IdRange = IdRange {
        first: 0x7e00_0000,
        last: 0x7eff_ffff,
    };

    /// The range's first id.
    pub fn first(self) -> u32 {
        self.first
    }

    /// The range's last id.
    pub fn last(self) -> u32 {
        self.last
    }

    /// The numbers of the range's blocks.
    pub fn blocks(self) -> RangeInclusive<u32> {
        self.first / ID_BLOCK..=self.last / ID_BLOCK
    }

    /// Whether the range holds the host id `id`.
    pub fn holds(self, id: u32) -> bool {
        (self.first..=self.last).contains(&id)
    }
}

impl Display for IdRange {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}-{}", self.first, self.last)
    }
}

impl FromStr for IdRange {
    type Err = LineError;

    fn from_str(text: &str) -> Result<IdRange, LineError> {
        let text = text.trim();
        let Some((first, last)) = text
            .split_once('-')
            .and_then(|(first, last)| Some((decimal(first)?, decimal(last)?)))
        else {
            return Err(LineError::IdRange(text.to_owned()));
        };
        if first > last {
            return Err(LineError::IdRangeBackward { first, last });
        }
        if first == 0 {
            return Err(LineError::IdRangeRoot { last });
        }
        if last == u32::MAX {
            return Err(LineError::IdRangeNoId { first });
        }
        if first % ID_BLOCK != 0 || last % ID_BLOCK != ID_BLOCK - 1 {
            return Err(LineError::IdRangeBlocks { first, last });
        }
        Ok(IdRange { first, last })
    }
}

/// The id that `text` is in decimal, where it is one. A sign or a space is
/// refused, though Rust's parser takes a `+`.
pub(crate) fn decimal(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A network device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and
/// `-`, other than `.`, `..`, `all`, and `default`. Linux refuses those four
/// too. The kernel takes more, but a name goes into an nftables table between
/// quotes, where a `"` would end it and a `*` would match other devices. A
/// device with another name is never an uplink, so the netwall errs toward
/// dropping.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceName(String);

impl DeviceName {
    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for DeviceName {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for DeviceName {
    type Err = LineError;

    fn from_str(text: &str) -> Result<DeviceName, LineError> {
        let fits = !text.is_empty()
            && text.len() <= 15
            && !matches!(text, "." | ".." | "all" | "default")
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._@-".contains(&byte));
        if fits {
            Ok(DeviceName(text.to_owned()))
        } else {
            Err(LineError::Device(text.to_owned()))
        }
    }
}

/// A settings file that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// A line of the file is refused.
    Line {
        /// The line's number, from 1.
        number: usize,
        /// The reason it is refused.
        kind: LineError,
    },
}

impl Display for SettingsError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            SettingsError::Line { number, kind } => write!(formatter, "line {number}: {kind}"),
        }
    }
}

impl Error for SettingsError {}

/// The reason a line of the settings file is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineError {
    /// The line is not `key = value`.
    NoEquals,
    /// The key is not one of the file's keys.
    Unknown(String),
    /// The key was given on an earlier line.
    Twice(String),
    /// The range is refused.
    Range(RangeError),
    /// A device's name is not one Pamir takes.
    Device(String),
    /// A device is named twice.
    DeviceTwice(String),
    /// The text is not two ids joined by `-`.
    IdRange(String),
    /// The id range's first id is above its last.
    IdRangeBackward {
        /// The range's first id.
        first: u32,
        /// The range's last id.
        last: u32,
    },
    /// The id range holds 0, root's id.
    IdRangeRoot {
        /// The range's last id.
        last: u32,
    },
    /// The id range holds 4294967295, the id that means no id.
    IdRangeNoId {
        /// The range's first id.
        first: u32,
    },
    /// The id range does not begin and end where a block of 65,536 ids does.
    IdRangeBlocks {
        /// The range's first id.
        first: u32,
        /// The range's last id.
        last: u32,
    },
}

impl Display for LineError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            LineError::NoEquals => formatter.write_str("not `key = value`"),
            LineError::Unknown(key) => write!(
                formatter,
                "`{key}` is not a setting: the settings are `range`, `uplinks`, and `id_range`"
            ),
            LineError::Twice(key) => write!(formatter, "`{key}` is given twice"),
            LineError::Range(error) => write!(formatter, "{error}"),
            LineError::Device(name) => write!(
                formatter,
                "`{name}` is not a device's name: 1 to 15 letters, digits, `.`, `_`, `@`, and \
                 `-`, other than `.`, `..`, `all`, and `default`; or `default` alone, for \
                 every device of a default route"
            ),
            LineError::DeviceTwice(name) => write!(formatter, "`{name}` is named twice"),
            LineError::IdRange(text) => write!(
                formatter,
                "`{text}` is not an id range: the first and the last id, in decimal, joined by `-`"
            ),
            LineError::IdRangeBackward { first, last } => write!(
                formatter,
                "the id range {first}-{last} ends before it begins"
            ),
            LineError::IdRangeRoot { last } => {
                write!(formatter, "the id range 0-{last} holds 0, root's id")
            }
            LineError::IdRangeNoId { first } => write!(
                formatter,
                "the id range {first}-4294967295 holds 4294967295, the id that means no id"
            ),
            LineError::IdRangeBlocks { first, last } => write!(
                formatter,
                "the id range {first}-{last} is not whole blocks of 65,536 ids, each beginning at \
                 a multiple of 65,536"
            ),
        }
    }
}

impl Error for LineError {}
