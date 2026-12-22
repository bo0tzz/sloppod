//! What the session pods linked to this replica last said of their memory (ADR 39), for its gauges and for resizing
//! them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sloppod_protocol::link::{MEMORY_REPORT_EVERY, Memory};
use uuid::Uuid;

/// How long a reading stands for its gauges: a pod reports at least every [`MEMORY_REPORT_EVERY`], so one older than
/// this is from a pod that's gone, or linked elsewhere.
pub const STALE: Duration = MEMORY_REPORT_EVERY.saturating_mul(3);

/// How long a reading is kept at all: as what a later one's `oom` counts are compared with, across a pod's links.
const KEEP: Duration = Duration::from_secs(3600);

/// What a pod's reading says is new since the one before it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct New {
    pub oom: u64,
    pub oom_kill: u64,
}

#[derive(Debug, Default)]
pub struct PodMemory(Mutex<HashMap<Uuid, (Memory, Instant)>>);

impl PodMemory {
    /// Keeps `reading` as the session's latest, and says what's new in it. The first reading this replica has of a
    /// session is taken as what's known already: a pod's counts reach back to its start, which another replica, or
    /// this one before, may have heard of. A count lower than the last means a new container, whose counts are all new.
    pub fn keep(&self, session: Uuid, reading: Memory, now: Instant) -> New {
        let mut readings = self.0.lock().unwrap();
        readings.retain(|_, (_, at)| now.saturating_duration_since(*at) < KEEP);
        let new = match readings.get(&session) {
            None => New::default(),
            Some((last, _)) => {
                let since = |now: u64, then: u64| if now < then { now } else { now - then };
                New {
                    oom: since(reading.events_oom, last.events_oom),
                    oom_kill: since(reading.events_oom_kill, last.events_oom_kill),
                }
            }
        };
        readings.insert(session, (reading, now));
        new
    }

    /// The readings that still stand, by session.
    pub fn standing(&self, now: Instant) -> Vec<(Uuid, Memory)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, (_, at))| now.saturating_duration_since(*at) < STALE)
            .map(|(id, (memory, _))| (*id, memory.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ooms(oom: u64, oom_kill: u64) -> Memory {
        Memory {
            events_oom: oom,
            events_oom_kill: oom_kill,
            ..Default::default()
        }
    }

    #[test]
    fn counts_ooms_since_the_first_reading_heard() {
        let memory = PodMemory::default();
        let (id, now) = (Uuid::new_v4(), Instant::now());
        assert_eq!(memory.keep(id, ooms(2, 1), now), New::default());
        assert_eq!(memory.keep(id, ooms(2, 1), now), New::default());
        assert_eq!(
            memory.keep(id, ooms(3, 3), now),
            New {
                oom: 1,
                oom_kill: 2
            }
        );
        // A new container starts its counts over.
        assert_eq!(
            memory.keep(id, ooms(1, 0), now),
            New {
                oom: 1,
                oom_kill: 0
            }
        );
    }

    #[test]
    fn stale_readings_stand_no_more_and_old_ones_go() {
        let memory = PodMemory::default();
        let (a, b, now) = (Uuid::new_v4(), Uuid::new_v4(), Instant::now());
        memory.keep(a, ooms(1, 0), now);
        let later = now + STALE;
        memory.keep(b, Memory::default(), later);
        let standing = memory.standing(later);
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].0, b);
        // Kept, though not standing, so a later reading's counts are compared with it.
        assert_eq!(memory.keep(a, ooms(1, 0), later), New::default());
        let much_later = later + KEEP;
        memory.keep(b, Memory::default(), much_later);
        assert_eq!(memory.keep(a, ooms(5, 0), much_later), New::default());
    }
}
