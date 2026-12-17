//! The removal of runs' output.

use std::{collections::BTreeSet, fs, io, path::Path, str::FromStr};

use pamir_identifiers::{Namespace, PodName};
use pamir_state_files::{Run, RunNumber};
use tracing::{info, warn};

/// The run numbered `number` of a pod, as its directories are named, where the
/// pod's names are names.
pub fn named(namespace: &str, pod: &str, number: RunNumber) -> Option<Run> {
    Some(Run {
        namespace: Namespace::from_str(namespace).ok()?,
        pod: PodName::from_str(pod).ok()?,
        number,
    })
}

/// Removes the directory of a run's output, and everything in it. The relay
/// writes the directory, and pamird trusts no name in it, so a link in it is
/// removed and not followed. A directory that is not there
/// counts as removed.
pub fn remove_output(directory: &Path) -> io::Result<()> {
    match fs::remove_dir_all(directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Removes the output under `logs` of each run that is not in `kept`, the runs
/// that the records hold. Output is left where pamird stopped after a run's
/// record was removed and before its output was, or where the worker's store
/// was lost. Only an entry that has a run's name is output. One that cannot be
/// removed is logged, and stops no other.
pub fn remove_stray_output(logs: &Path, kept: &BTreeSet<Run>) -> io::Result<()> {
    let entries = match fs::read_dir(logs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let stray: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(run_of)
                .is_some_and(|run| !kept.contains(&run))
        })
        .map(|entry| entry.path())
        .collect();
    if !stray.is_empty() {
        info!(
            "removing the output of {} runs that no record names",
            stray.len()
        );
    }
    for directory in stray {
        if let Err(error) = remove_output(&directory) {
            warn!(
                directory = %directory.display(),
                "output that no record names is left: {error}"
            );
        }
    }
    Ok(())
}

/// The run that a directory's name names.
fn run_of(name: &str) -> Option<Run> {
    let [namespace, pod, number] = name.split('.').collect::<Vec<_>>()[..] else {
        return None;
    };
    named(namespace, pod, RunNumber::from_str(number).ok()?)
}
