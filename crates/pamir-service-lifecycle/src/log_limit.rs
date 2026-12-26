//! [`LogLimit`], the rule for what a peer that no one trusts may write in a
//! service's log.

use std::{collections::HashMap, hash::Hash, time::Duration};

use tokio::time::Instant;

/// The least time between two lines of one kind.
const BETWEEN_LINES: Duration = Duration::from_secs(60);

/// Which of the things that a peer causes are logged, by their kinds. The
/// first of a kind is logged at once. After it, at most one line a minute is,
/// each with how many of its kind came since the line before, so a peer that
/// sends without end fills no log, and what it does still shows. It keeps no
/// timer: the minute is looked at when another of the kind comes.
#[derive(Clone, Debug)]
pub struct LogLimit<K>(HashMap<K, Kind>);

/// The last line of one kind, and those held back since.
#[derive(Clone, Copy, Debug)]
struct Kind {
    logged: Instant,
    held: u64,
}

impl<K: Eq + Hash> LogLimit<K> {
    pub fn new() -> Self {
        Self(HashMap::new())
    }

    /// Whether one more of `kind` is logged now: gives how many came since the
    /// last line and were held back, or nothing where this one is held back
    /// too.
    pub fn log(&mut self, kind: K) -> Option<u64> {
        let now = Instant::now();
        let Some(known) = self.0.get_mut(&kind) else {
            self.0.insert(
                kind,
                Kind {
                    logged: now,
                    held: 0,
                },
            );
            return Some(0);
        };
        if now.duration_since(known.logged) < BETWEEN_LINES {
            known.held += 1;
            return None;
        }
        let held = known.held;
        *known = Kind {
            logged: now,
            held: 0,
        };
        Some(held)
    }
}

impl<K: Eq + Hash> Default for LogLimit<K> {
    fn default() -> Self {
        Self::new()
    }
}
