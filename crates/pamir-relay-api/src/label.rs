//! The labels a pod carries, who manages a pod, and the entries of a caller
//! list.

use std::{
    collections::HashMap,
    fmt::{self, Display, Formatter},
};

use pamir_identifiers::PodName;

use crate::{ShapeError, error::parse, schema, set};

/// A label a pod carries. Labels are matched and never part of a path, so
/// they are not held to the rule for names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Label {
    pub key: String,
    pub value: String,
}

/// A set of labels, sorted by key, with no key twice.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Labels(Vec<Label>);

impl Labels {
    /// Sorts the labels by key. Fails if two have one key.
    pub fn new(mut labels: Vec<Label>) -> Result<Self, ShapeError> {
        set::sort(
            &mut labels,
            "labels",
            |first, second| first.key.cmp(&second.key),
            |label| label.key.clone(),
        )?;
        Ok(Self(labels))
    }

    pub fn as_slice(&self) -> &[Label] {
        &self.0
    }

    /// Returns `true` if these labels hold every label of `entry`, each with
    /// its value. A caller list's entry by label admits a pod whose labels
    /// carry every label of the entry.
    pub fn carries(&self, entry: &Self) -> bool {
        entry.0.iter().all(|label| {
            self.0
                .binary_search_by(|own| own.key.cmp(&label.key))
                .is_ok_and(|index| self.0.get(index) == Some(label))
        })
    }
}

/// Who manages a pod. The pod's message says how the pod was made, and the
/// relay goes by that and never by anything the pod says of itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Manager {
    /// Made through the admin socket, and may go past its namespace's limits.
    Operator,
    /// Held to its namespace's limits.
    Tenant,
}

/// An entry of a caller list: a kind of pod, and then one pod of that kind by
/// its name, or every pod of that kind that carries a set of labels. The kind
/// is part of the entry so that no tenant pod is taken for an operator pod,
/// whatever its name or its labels.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Caller {
    manager: Manager,
    who: Who,
}

/// Which pods of its kind a caller list's entry admits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Who {
    Pod(PodName),
    Labels(Labels),
}

impl Caller {
    pub fn pod(manager: Manager, pod: PodName) -> Self {
        Self {
            manager,
            who: Who::Pod(pod),
        }
    }

    /// Fails if `labels` is empty: such an entry would admit every pod of the
    /// kind.
    pub fn labels(manager: Manager, labels: Labels) -> Result<Self, ShapeError> {
        if labels.0.is_empty() {
            return Err(ShapeError::NoLabels);
        }
        Ok(Self {
            manager,
            who: Who::Labels(labels),
        })
    }

    pub fn manager(&self) -> Manager {
        self.manager
    }

    pub fn who(&self) -> &Who {
        &self.who
    }
}

impl Display for Caller {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let kind = match self.manager {
            Manager::Operator => "operator",
            Manager::Tenant => "tenant",
        };
        match &self.who {
            Who::Pod(pod) => write!(formatter, "the {kind} pod {pod}"),
            Who::Labels(labels) => {
                write!(formatter, "{kind} pods carrying")?;
                for label in &labels.0 {
                    write!(formatter, " {}={}", label.key, label.value)?;
                }
                Ok(())
            }
        }
    }
}

impl From<&Labels> for HashMap<String, String> {
    fn from(labels: &Labels) -> Self {
        labels
            .0
            .iter()
            .map(|label| (label.key.clone(), label.value.clone()))
            .collect()
    }
}

impl From<HashMap<String, String>> for Labels {
    fn from(labels: HashMap<String, String>) -> Self {
        let mut labels: Vec<Label> = labels
            .into_iter()
            .map(|(key, value)| Label { key, value })
            .collect();
        labels.sort();
        Self(labels)
    }
}

impl From<Manager> for schema::Manager {
    fn from(manager: Manager) -> Self {
        match manager {
            Manager::Operator => Self::Operator,
            Manager::Tenant => Self::Tenant,
        }
    }
}

/// Reads who manages a pod, or the pods a caller list's entry admits.
pub(crate) fn manager(manager: schema::Manager) -> Result<Manager, ShapeError> {
    match manager {
        schema::Manager::Operator => Ok(Manager::Operator),
        schema::Manager::Tenant => Ok(Manager::Tenant),
        schema::Manager::Unspecified => Err(ShapeError::Missing { field: "manager" }),
    }
}

impl From<&Caller> for schema::Caller {
    fn from(caller: &Caller) -> Self {
        Self {
            manager: schema::Manager::from(caller.manager).into(),
            who: Some(match &caller.who {
                Who::Pod(pod) => schema::caller::Who::Pod(pod.to_string()),
                Who::Labels(labels) => schema::caller::Who::Labels(schema::LabelSet {
                    labels: labels.into(),
                }),
            }),
        }
    }
}

impl TryFrom<schema::Caller> for Caller {
    type Error = ShapeError;

    fn try_from(message: schema::Caller) -> Result<Self, ShapeError> {
        let manager = manager(message.manager())?;
        match message.who {
            Some(schema::caller::Who::Pod(pod)) => {
                Ok(Self::pod(manager, parse("callers.pod", &pod)?))
            }
            Some(schema::caller::Who::Labels(set)) => Self::labels(manager, set.labels.into()),
            None => Err(ShapeError::Missing {
                field: "callers.who",
            }),
        }
    }
}
