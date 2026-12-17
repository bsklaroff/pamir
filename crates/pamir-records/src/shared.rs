//! The messages that pass between the roles, and the rules about them that
//! both roles read: a pod's key, whether a pod has a netshim, the arithmetic
//! of the times a record holds, and the deciding of several changes as one.

use std::{cmp::Ordering, collections::HashSet, fmt::Write, hash::Hash};

use pamir_database::{Decision, Records};
use prost_types::{Duration, Timestamp};

/// The shared schema, generated from `proto/pamir/records/shared`: pods,
/// their specs and runs, the config a worker is sent, and the statuses it
/// reports.
pub use crate::generated::pamir::records::shared as schema;
use schema::{Pod, PodSpec};

/// The name of Pamir's own container in a run.
pub const NETSHIM: &str = "netshim";

/// A pod's key in either role's store: its namespace, a dot, and its name.
/// Neither name holds a dot, so the key comes apart one way.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PodKey {
    pub namespace: String,
    pub name: String,
}

impl PodKey {
    /// The key of `pod`.
    pub fn of(pod: &Pod) -> PodKey {
        PodKey {
            namespace: pod.namespace.clone(),
            name: pod.name.clone(),
        }
    }

    /// The key as the text the store keeps.
    pub fn text(&self) -> String {
        let mut text = String::with_capacity(self.namespace.len() + 1 + self.name.len());
        // Writing to a `String` does not fail.
        let _ = write!(text, "{}.{}", self.namespace, self.name);
        text
    }
}

/// Whether a run of a pod with `spec` has a netshim. Pamir adds netshim to a
/// pod that names an egress proxy, declares a listener, or names an
/// upstream, and to no other.
pub fn has_netshim(spec: &PodSpec) -> bool {
    spec.egress_proxy.is_some() || !spec.listeners.is_empty() || !spec.upstreams.is_empty()
}

/// Orders two times, by seconds and then nanoseconds.
pub fn compare_times(one: &Timestamp, other: &Timestamp) -> Ordering {
    (one.seconds, one.nanos).cmp(&(other.seconds, other.nanos))
}

/// The time `duration` after `time`. A sum past the largest time is the
/// largest time.
pub fn later(time: &Timestamp, duration: &Duration) -> Timestamp {
    let nanos = i64::from(time.nanos) + i64::from(duration.nanos);
    let seconds = time
        .seconds
        .saturating_add(duration.seconds)
        .saturating_add(nanos.div_euclid(1_000_000_000));
    Timestamp {
        seconds,
        nanos: i32::try_from(nanos.rem_euclid(1_000_000_000)).unwrap_or_default(),
    }
}

/// Decides `changes` as one change: each against the state that the ones
/// before it leave, with every write in order, and each effect once, as
/// `key` tells effects apart. The first refusal refuses them all. A list of
/// what a role should hold is decided so, and a role's state is persistent,
/// so its copy costs a pointer. An effect already given is found in a set,
/// so a list of thousands of pods is decided in time that grows with its
/// length.
pub(crate) fn in_turn<R, E, K>(
    state: &R::State,
    changes: Vec<R::Change>,
    key: impl Fn(&E) -> K,
) -> Decision<R>
where
    R: Records<Stored = Vec<E>>,
    R::State: Clone,
    K: Eq + Hash,
{
    let mut working = state.clone();
    let mut effects = Vec::new();
    let mut given = HashSet::new();
    let mut writes = Vec::new();
    for change in changes {
        let (stored, written) = R::decide(&working, change)?;
        for write in &written {
            R::apply(&mut working, write, 0);
        }
        for effect in stored {
            if given.insert(key(&effect)) {
                effects.push(effect);
            }
        }
        writes.extend(written);
    }
    Ok((effects, writes))
}
