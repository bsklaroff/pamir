//! The place of containerd's store, and Pamir's verdict on containerd's
//! version.

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    path::PathBuf,
};

use tonic::Status;

use crate::{
    api::containerd::services::introspection::v1::{Plugin, PluginsRequest},
    client::Containerd,
};

/// The type of the plugin that keeps content.
const CONTENT_PLUGIN: &str = "io.containerd.content.v1";

/// The type of a plugin that keeps snapshots.
const SNAPSHOTTER_PLUGIN: &str = "io.containerd.snapshotter.v1";

/// The type of the plugin that keeps containerd's records.
const METADATA_PLUGIN: &str = "io.containerd.metadata.v1";

/// containerd's report of its store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    /// The root of containerd's content store. It holds every blob and
    /// every upload.
    pub content: PathBuf,
    /// The directory that holds one snapshotter's snapshots.
    pub snapshots: PathBuf,
    /// The way namespaces share blobs: `shared`, containerd's usual
    /// setting, or `isolated`.
    pub sharing: String,
}

/// A failure to learn where the store is.
#[derive(Debug)]
pub enum StoreError {
    /// containerd reported no plugin of a type, or none of that type with
    /// the id the caller gave.
    NoPlugin {
        /// The plugin's type.
        plugin: &'static str,
        /// The id asked for, a snapshotter's name.
        id: Option<String>,
    },
    /// containerd reported the plugin with no such export.
    NoExport {
        /// The plugin's type.
        plugin: &'static str,
        /// The plugin's id.
        id: String,
        /// The export that was missing.
        export: &'static str,
    },
    /// containerd reported the plugin, and that it did not load.
    NotLoaded {
        /// The plugin's type.
        plugin: &'static str,
        /// The plugin's id.
        id: String,
        /// The reason containerd gave.
        reason: String,
    },
    /// The call failed.
    Call(Status),
}

impl Display for StoreError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlugin { plugin, id: None } => {
                write!(
                    formatter,
                    "containerd reported no plugin of type `{plugin}`"
                )
            }
            Self::NoPlugin {
                plugin,
                id: Some(id),
            } => write!(
                formatter,
                "containerd reported no plugin `{id}` of type `{plugin}`"
            ),
            Self::NoExport { plugin, id, export } => write!(
                formatter,
                "containerd reported no `{export}` for its plugin `{id}` of type `{plugin}`"
            ),
            Self::NotLoaded { plugin, id, reason } => write!(
                formatter,
                "containerd's plugin `{id}` of type `{plugin}` did not load: {reason}"
            ),
            Self::Call(status) => write!(formatter, "{status}"),
        }
    }
}

impl Error for StoreError {}

/// Asks containerd where its content and one snapshotter's snapshots are
/// kept, and how it shares content. Pamir then assumes no path.
///
/// containerd reports a plugin that did not load as well, with its exports
/// and the reason. A plugin that did not load is refused: the content
/// store, the snapshotter, or the metadata store.
pub async fn store(containerd: &Containerd, snapshotter: &str) -> Result<Store, StoreError> {
    let plugins = containerd
        .introspection()
        .plugins(PluginsRequest::default())
        .await
        .map_err(StoreError::Call)?
        .into_inner()
        .plugins;
    let export = |plugin: &'static str, id: Option<&str>, export: &'static str| {
        let found = plugins
            .iter()
            .filter(|found: &&Plugin| found.r#type == plugin)
            .find(|found| id.is_none_or(|id| found.id == id))
            .ok_or_else(|| StoreError::NoPlugin {
                plugin,
                id: id.map(str::to_owned),
            })?;
        if let Some(error) = &found.init_err {
            return Err(StoreError::NotLoaded {
                plugin,
                id: found.id.clone(),
                reason: error.message.clone(),
            });
        }
        found
            .exports
            .get(export)
            .cloned()
            .ok_or_else(|| StoreError::NoExport {
                plugin,
                id: found.id.clone(),
                export,
            })
    };
    Ok(Store {
        content: export(CONTENT_PLUGIN, None, "root")?.into(),
        snapshots: export(SNAPSHOTTER_PLUGIN, Some(snapshotter), "root")?.into(),
        sharing: export(METADATA_PLUGIN, None, "policy")?,
    })
}

/// Pamir's verdict on a containerd of some version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The containerd is older than the release Pamir needs, and lacks calls
    /// Pamir makes. Pamir starts, unpacks, and pulls nothing there.
    Refused,
    /// The containerd is of the release Pamir needs.
    Used,
    /// The containerd is newer, or its version does not read. Pamir uses it
    /// and warns that it does.
    UsedWithWarning,
}

/// The release of containerd that Pamir needs: 2.4.
const RELEASE: (u64, u64) = (2, 4);

/// Judges a version as containerd reports it, `v2.4.1` or `2.4.1`.
///
/// A version that does not read is used with a warning, as a newer one is:
/// refusing what cannot be read would refuse every release not yet made. A
/// version with a major number alone is judged by that number.
pub fn judge(version: &str) -> Verdict {
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
    let mut number = || parts.next().and_then(|part| part.parse::<u64>().ok());
    match (number(), number()) {
        (Some(major), Some(minor)) if (major, minor) < RELEASE => Verdict::Refused,
        (Some(major), Some(minor)) if (major, minor) == RELEASE => Verdict::Used,
        (Some(major), None) if major < RELEASE.0 => Verdict::Refused,
        (Some(_), Some(_) | None) | (None, _) => Verdict::UsedWithWarning,
    }
}
