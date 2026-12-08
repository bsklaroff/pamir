//! Locked memory, and the mark that the process is not to be dumped, so that
//! a service's memory is never written to a core file.
//!
//! A service locks all of its memory, so that a machine short of memory
//! never makes it wait for its own pages to be read back in. Such a wait
//! stalls whatever the service is doing, every call and connection it serves,
//! and a long one misses the watchdog.
//!
//! A service takes the lock itself as it starts, with `mlockall`. The kernel
//! holds the lock to the process's limit on locked memory, which systemd sets
//! from the unit's `LimitMEMLOCK=`, so each unit sets
//! `LimitMEMLOCK=infinity`. Under a finite limit, glibc's `malloc` runs
//! hundreds of times slower, and the service fails once its memory passes the
//! limit. So a service refuses to start when its limit on locked memory is
//! finite. A test runs a service unlocked, since only root can raise the
//! limit.

use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fmt::{self, Display, Formatter},
    fs, io,
};

use rustix::{
    mm::{MlockAllFlags, mlockall},
    process::{DumpableBehavior, Resource, getrlimit, set_dumpable_behavior},
};

/// The variable that runs a service with its memory unlocked. No unit sets
/// it and install never writes it: it is for tests.
pub(crate) const SKIP_VARIABLE: &str = "PAMIR_SKIP_MEMORY_LOCK";

/// The decision on the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lock {
    /// Lock all memory.
    Take,
    /// Run unlocked, as a test asked.
    Skip,
    /// Refuse to start: the limit, in bytes, is finite.
    Refuse { limit: u64 },
}

/// How a service stands once the lock is decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Locked {
    /// All memory is locked, and the kernel counts this many kB as locked
    /// (`VmLck`), where it said.
    Taken { kilobytes: Option<u64> },
    /// The memory is not locked, as a test asked.
    Skipped,
}

/// A failure of the lock. It ends the start.
#[derive(Debug)]
pub(crate) enum LockError {
    /// The variable that skips the lock holds something other than `1`.
    Skip(OsString),
    /// The limit on locked memory is finite.
    Limit(u64),
    /// The kernel refused the lock.
    Lock(io::Error),
}

impl Display for LockError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Skip(value) => write!(
                formatter,
                "{SKIP_VARIABLE} is `{}`, and only `1` runs the service unlocked",
                value.to_string_lossy()
            ),
            LockError::Limit(limit) => write!(
                formatter,
                "the limit on locked memory is {limit} bytes, and the service locks all of its \
                 memory: its unit sets `LimitMEMLOCK=infinity`"
            ),
            LockError::Lock(error) => write!(formatter, "the memory could not be locked: {error}"),
        }
    }
}

impl Error for LockError {}

/// Decides from the limit on locked memory, where `None` is no limit, and
/// from the value of `PAMIR_SKIP_MEMORY_LOCK`. The rule goes by the limit
/// alone, and not by `CAP_IPC_LOCK`. pamird holds that capability as root,
/// and under its unit the limit is infinite either way.
pub(crate) fn decide(limit: Option<u64>, skip: Option<&OsStr>) -> Result<Lock, LockError> {
    match (skip, limit) {
        (Some(value), _) if value == "1" => Ok(Lock::Skip),
        (Some(value), _) => Err(LockError::Skip(value.to_owned())),
        (None, None) => Ok(Lock::Take),
        (None, Some(limit)) => Ok(Lock::Refuse { limit }),
    }
}

/// Locks all memory, as `decide` has it. The lock covers what is mapped now
/// and what is mapped later, whole, and not page by page as it is touched
/// (`MCL_ONFAULT`). Page by page would leave code that has never run to be
/// read from the disk the first time it runs. Such code is most often an
/// error path, and runs first when something has already gone wrong.
pub(crate) fn lock(skip: Option<&OsStr>) -> Result<Locked, LockError> {
    match decide(getrlimit(Resource::Memlock).current, skip)? {
        Lock::Skip => Ok(Locked::Skipped),
        Lock::Refuse { limit } => Err(LockError::Limit(limit)),
        Lock::Take => {
            mlockall(MlockAllFlags::CURRENT | MlockAllFlags::FUTURE)
                .map_err(|error| LockError::Lock(error.into()))?;
            Ok(Locked::Taken {
                kilobytes: locked_kilobytes(),
            })
        }
    }
}

/// The kilobytes the kernel counts as locked, from `/proc/self/status`.
fn locked_kilobytes() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmLck:"))?;
    line.trim_start_matches("VmLck:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()
}

/// Marks the process not to be dumped. The kernel then makes no core of it,
/// whatever the host does with cores: a host that hands cores to a program
/// of its own ignores the unit's `LimitCORE=0`. A core of pamird would hold
/// each pod's spec, and so its environment, on the disk.
pub(crate) fn keep_out_of_cores() -> io::Result<()> {
    set_dumpable_behavior(DumpableBehavior::NotDumpable).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use insta::assert_snapshot;

    use super::decide;

    /// Each case of the decision, with the limit and the variable as the
    /// process would find them.
    #[test]
    fn decides_on_the_lock() {
        let cases = [
            (None, None),
            (Some(8 * 1024 * 1024), None),
            (Some(8 * 1024 * 1024), Some(OsStr::new("1"))),
            (None, Some(OsStr::new("1"))),
            (None, Some(OsStr::new("yes"))),
        ];
        let decided = cases
            .iter()
            .map(|(limit, skip)| match decide(*limit, *skip) {
                Ok(lock) => format!("{limit:?}, {skip:?}: {lock:?}"),
                Err(error) => format!("{limit:?}, {skip:?}: {error}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_snapshot!(decided, @r#"
        None, None: Take
        Some(8388608), None: Refuse { limit: 8388608 }
        Some(8388608), Some("1"): Skip
        None, Some("1"): Skip
        None, Some("yes"): PAMIR_SKIP_MEMORY_LOCK is `yes`, and only `1` runs the service unlocked
        "#);
    }
}
