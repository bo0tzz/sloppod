//! What the runtime keeps for its own small model calls (ADR 26); making them stays in the runtime.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

/// A utility session asked nothing for this long is parked.
const PARK_AFTER: Duration = Duration::from_secs(600);

#[derive(Default)]
pub struct Inference {
    /// One judgement at a time per owner.
    owners: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// When each utility session was last asked something.
    last_used: StdMutex<HashMap<Uuid, Instant>>,
    /// Sessions sent a turn-end notice: the next turn that ends there is the answer to it, and isn't checked.
    pub nudged: StdMutex<HashSet<Uuid>>,
}

impl Inference {
    pub fn lock(&self, owner: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.owners
            .lock()
            .unwrap()
            .entry(owner.to_owned())
            .or_default()
            .clone()
    }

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
