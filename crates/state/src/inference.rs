//! What the runtime keeps for its own small model calls (ADR 26); making them stays in the runtime.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use uuid::Uuid;

/// A utility session asked nothing for this long is parked.
const PARK_AFTER: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct Inference {
    /// When each utility session was last asked something.
    last_used: StdMutex<HashMap<Uuid, Instant>>,
    /// Sessions sent a turn-end notice: the next turn that ends there is the answer to it, and isn't checked.
    pub nudged: StdMutex<HashSet<Uuid>>,
    /// Each session's undecided proposals it was reminded to check still stand, with why (`pushed`, `proposed`): each
    /// is reminded of once for each reason, so a reminder after a routine push leaves one for a replacement.
    pub reminded: StdMutex<HashMap<Uuid, HashSet<(Uuid, &'static str)>>>,
    /// Since when each session's turns have gone unchecked for stale proposals: a turn skipped while work went on
    /// elsewhere (a replacement in review) leaves what it did for the next check.
    pub unchecked_since: StdMutex<HashMap<Uuid, chrono::DateTime<chrono::Utc>>>,
}

impl Inference {
    pub fn used(&self, session: Uuid) {
        self.last_used
            .lock()
            .unwrap()
            .insert(session, Instant::now());
    }

    /// Whether a utility session hasn't been asked anything for a while.
    pub fn idle(&self, session: Uuid) -> bool {
        self.last_used
            .lock()
            .unwrap()
            .get(&session)
            .is_none_or(|at| at.elapsed() >= PARK_AFTER)
    }
}
