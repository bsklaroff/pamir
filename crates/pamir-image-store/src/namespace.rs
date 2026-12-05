//! The containerd namespace of a Pamir namespace, the label that marks one
//! Pamir made, and the decision over one that containerd's listing names.
//!
//! containerd's listing of namespaces is the one answer that shows a
//! namespace to be absent. Its `Get` of a namespace that does not exist
//! answers with success and no labels, as it does for a namespace with no
//! label. [`take_up`] therefore decides from the listing. See
//! `docs/reference/internals/image-store.md`.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use pamir_wire_format::name::Namespace;

/// The label Pamir writes on a containerd namespace it makes. The label's
/// value is the Pamir namespace's name.
pub const NAMESPACE_LABEL: &str = "pamir.dev/namespace";

/// The containerd namespace that holds one Pamir namespace's images,
/// containers, and leases.
///
/// Making one cannot fail. containerd takes as an identifier every DNS
/// label that has no two hyphens in a row, and a [`Namespace`] is one. An
/// identifier has at most 76 bytes, and `pamir-` and a name of 63 have 69.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContainerdNamespace {
    namespace: Namespace,
    text: Box<str>,
}

impl ContainerdNamespace {
    /// The start of every containerd namespace Pamir makes. The Pamir
    /// namespace's name follows it.
    pub const PREFIX: &str = "pamir-";

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The Pamir namespace this containerd namespace holds.
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// The labels that mark the containerd namespace as one Pamir made, to be
    /// written when it is made.
    pub fn labels(&self) -> BTreeMap<String, String> {
        BTreeMap::from([(
            NAMESPACE_LABEL.to_owned(),
            self.namespace.as_str().to_owned(),
        )])
    }
}

impl From<&Namespace> for ContainerdNamespace {
    fn from(namespace: &Namespace) -> Self {
        Self {
            namespace: namespace.clone(),
            text: format!("{}{namespace}", Self::PREFIX).into(),
        }
    }
}

/// The containerd namespace's name is not [`ContainerdNamespace::PREFIX`] and
/// a namespace's name, so Pamir did not make the containerd namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContainerdNamespaceError;

impl Display for ContainerdNamespaceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Pamir did not make the containerd namespace: its name is not `{}` and a namespace's name",
            ContainerdNamespace::PREFIX
        )
    }
}

impl Error for ContainerdNamespaceError {}

impl FromStr for ContainerdNamespace {
    type Err = ContainerdNamespaceError;

    fn from_str(text: &str) -> Result<Self, ContainerdNamespaceError> {
        let namespace = text
            .strip_prefix(Self::PREFIX)
            .and_then(|name| name.parse::<Namespace>().ok())
            .ok_or(ContainerdNamespaceError)?;
        Ok(Self::from(&namespace))
    }
}

impl Display for ContainerdNamespace {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

/// The decision over a namespace's containerd namespace, as [`take_up`]
/// makes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeUp {
    /// The containerd namespace does not exist. It is to be made, with
    /// [`ContainerdNamespace::labels`].
    Make,
    /// The containerd namespace exists and carries [`NAMESPACE_LABEL`] with
    /// this namespace's name. This namespace may use it.
    Take,
    /// The containerd namespace exists, and this namespace may not use it.
    /// It is to be left alone, and the namespace refused.
    Refuse(Refusal),
}

/// The reason a containerd namespace that exists is not taken up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The containerd namespace has no [`NAMESPACE_LABEL`]. containerd makes
    /// a namespace at the first write into it, so another program made this
    /// one.
    Unlabelled,
    /// The containerd namespace carries [`NAMESPACE_LABEL`] with this value,
    /// and the value is not this namespace's name.
    LabelledFor(String),
}

impl Display for Refusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlabelled => write!(
                formatter,
                "the containerd namespace exists and has no `{NAMESPACE_LABEL}` label, so Pamir \
                 did not make it"
            ),
            Self::LabelledFor(name) => write!(
                formatter,
                "the containerd namespace's `{NAMESPACE_LABEL}` label names another namespace, \
                 {name:?}"
            ),
        }
    }
}

impl Error for Refusal {}

/// Decides what becomes of a namespace's containerd namespace, from
/// containerd's listing of namespaces.
///
/// `found` is `None` where the listing does not name the containerd
/// namespace. It is `Some` where the listing names it, with the labels the
/// listing gives for it.
///
/// The caller must not take `found` from containerd's `Get`. `Get` answers
/// with success and no labels for a namespace that does not exist, so it
/// does not tell an absent namespace from one with no label.
pub fn take_up(namespace: &Namespace, found: Option<&BTreeMap<String, String>>) -> TakeUp {
    let Some(labels) = found else {
        return TakeUp::Make;
    };
    match labels.get(NAMESPACE_LABEL) {
        None => TakeUp::Refuse(Refusal::Unlabelled),
        Some(name) if name == namespace.as_str() => TakeUp::Take,
        Some(name) => TakeUp::Refuse(Refusal::LabelledFor(name.clone())),
    }
}
