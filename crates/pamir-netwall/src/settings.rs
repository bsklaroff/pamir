//! pamird's settings for the node. Install chooses them on the machine and
//! writes them to `/etc/pamir/pamird.conf`, and pamird reads them at every
//! start. The file holds nothing else, so a change to it is a change that
//! pamird takes only at a restart.

use std::{
    error::Error,
    fmt::{self, Display, Formatter, Write},
    str::FromStr,
};

use crate::{Range, RangeError};

/// Where the settings are, from the root of the host's files.
pub const SETTINGS_PATH: &str = "etc/pamir/pamird.conf";

/// The uplinks' value that means every device of a default route, as
/// iproute2 names the default route. Linux refuses a device named `default`,
/// so no list of names reads as it.
const DEFAULT_ROUTES: &str = "default";

/// pamird's settings for the node. Each depends on the machine, so install
/// chooses it there, and no other node shares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The range that holds the netwall's addresses and every `internet`
    /// pod's address.
    pub range: Range,
    /// The devices through which a pod's packets may leave the host.
    pub uplinks: Uplinks,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            range: Range::DEFAULT,
            uplinks: Uplinks::DefaultRoutes,
        }
    }
}

impl Settings {
    /// The settings as the file's text, every key written out so that a
    /// person reading the file sees each value in force.
    pub fn to_text(&self) -> String {
        let mut text = String::from(
            "# pamird's settings for this node. `pamir install` writes them and keeps\n\
             # them during every upgrade. pamird reads them when it starts.\n",
        );
        let _ = writeln!(text, "range = {}", self.range);
        let _ = writeln!(text, "uplinks = {}", self.uplinks);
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
}

impl Display for LineError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            LineError::NoEquals => formatter.write_str("not `key = value`"),
            LineError::Unknown(key) => write!(
                formatter,
                "`{key}` is not a setting: the settings are `range` and `uplinks`"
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
        }
    }
}

impl Error for LineError {}
