//! What the session pods linked to this replica last said of their memory (ADR 39), for its gauges and for resizing
//! them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sloppod_protocol::link::{MEMORY_REPORT_EVERY, Memory};
use uuid::Uuid;

/// How long a reading stands for its gauges: a pod reports at least every [`MEMORY_REPORT_EVERY`], so one older than
/// this is from a pod that's gone quiet.
pub const STALE: Duration = MEMORY_REPORT_EVERY.saturating_mul(3);

/// What a pod's reading says is new since the one before it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct New {
    pub oom: u64,
    pub oom_kill: u64,
}

#[derive(Debug, Default)]
struct Readings {
    latest: HashMap<Uuid, (Memory, Instant)>,
    /// How many links each session has to this replica now. A session's reading is kept only while it has one, so one
    /// handed to another replica (ADR 38) is reported from there alone, and one that comes back starts afresh rather
    /// than from counts the other replica has since reported.
    links: HashMap<Uuid, usize>,
}

#[derive(Debug, Default)]
pub struct PodMemory(Mutex<Readings>);

/// A session's link to this replica, while it lasts.
pub struct Linked<'a> {
    memory: &'a PodMemory,
    session: Uuid,
}

impl Drop for Linked<'_> {
    fn drop(&mut self) {
        let mut readings = self.memory.0.lock().unwrap();
        if let Some(n) = readings.links.get_mut(&self.session) {
            *n -= 1;
            if *n == 0 {
                readings.links.remove(&self.session);
                readings.latest.remove(&self.session);
            }
        }
    }
}

impl PodMemory {
    /// Counts a link of the session's to this replica, until what it returns is dropped.
    pub fn link(&self, session: Uuid) -> Linked<'_> {
        *self.0.lock().unwrap().links.entry(session).or_default() += 1;
        Linked {
            memory: self,
            session,
        }
    }

    /// Keeps `reading` as the session's latest, and says what's new in it. Counts are compared with the last reading
    /// of the same container; a new container's are all new. The first reading on a link is taken as known already:
    /// its pod's counts reach back to the container's start, which another replica, or an earlier link, may have
    /// reported.
    pub fn keep(&self, session: Uuid, reading: Memory, now: Instant) -> New {
        let mut readings = self.0.lock().unwrap();
        let new = match readings.latest.get(&session) {
            None => New::default(),
            Some((last, _)) if last.container != reading.container => New {
                oom: reading.events_oom,
                oom_kill: reading.events_oom_kill,
            },
            Some((last, _)) => New {
                oom: reading.events_oom.saturating_sub(last.events_oom),
                oom_kill: reading.events_oom_kill.saturating_sub(last.events_oom_kill),
            },
        };
        readings.latest.insert(session, (reading, now));
        new
    }

    /// The readings that still stand, by session: recent, of a session linked here.
    pub fn standing(&self, now: Instant) -> Vec<(Uuid, Memory)> {
        let readings = self.0.lock().unwrap();
        readings
            .latest
            .iter()
            .filter(|(id, (_, at))| {
                readings.links.contains_key(id) && now.saturating_duration_since(*at) < STALE
            })
            .map(|(id, (memory, _))| (*id, memory.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ooms(container: Uuid, oom: u64, oom_kill: u64) -> Memory {
        Memory {
            events_oom: oom,
            events_oom_kill: oom_kill,
            container: Some(container),
            ..Default::default()
        }
    }

    #[test]
    fn counts_ooms_since_the_first_reading_heard() {
        let memory = PodMemory::default();
        let (id, c, now) = (Uuid::new_v4(), Uuid::new_v4(), Instant::now());
        assert_eq!(memory.keep(id, ooms(c, 2, 1), now), New::default());
        assert_eq!(memory.keep(id, ooms(c, 2, 1), now), New::default());
        assert_eq!(
            memory.keep(id, ooms(c, 3, 3), now),
            New {
                oom: 1,
                oom_kill: 2
            }
        );
    }

    #[test]
    fn a_new_container_s_counts_are_all_new_however_high() {
        let memory = PodMemory::default();
        let (id, now) = (Uuid::new_v4(), Instant::now());
        memory.keep(id, ooms(Uuid::new_v4(), 1, 1), now);
        assert_eq!(
            memory.keep(id, ooms(Uuid::new_v4(), 1, 2), now),
            New {
                oom: 1,
                oom_kill: 2
            }
        );
    }

    #[test]
    fn only_a_recent_reading_on_a_live_link_stands() {
        let memory = PodMemory::default();
        let (a, b, c, now) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Instant::now(),
        );
        let (linked_a, linked_b) = (memory.link(a), memory.link(b));
        memory.keep(a, ooms(c, 1, 0), now);
        let later = now + STALE;
        memory.keep(b, Memory::default(), later);
        let standing = memory.standing(later);
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].0, b);
        // Handed over: its last reading here stands no more.
        drop(linked_b);
        assert!(memory.standing(later).is_empty());
        // A stale reading still counts what's new on the same link.
        assert_eq!(
            memory.keep(a, ooms(c, 2, 0), later),
            New {
                oom: 1,
                oom_kill: 0
            }
        );
        drop(linked_a);
    }

    #[test]
    fn a_session_linked_again_starts_afresh() {
        let memory = PodMemory::default();
        let (id, c, now) = (Uuid::new_v4(), Uuid::new_v4(), Instant::now());
        let linked = memory.link(id);
        memory.keep(id, ooms(c, 1, 0), now);
        drop(linked);
        // Another replica held it meanwhile and reported the second OOM; this one doesn't count it again, nor show
        // the old reading before the new link's first.
        let _linked = memory.link(id);
        assert!(memory.standing(now).is_empty());
        assert_eq!(memory.keep(id, ooms(c, 2, 0), now), New::default());
    }

    #[test]
    fn a_link_counts_until_its_last_goes() {
        let memory = PodMemory::default();
        let (id, now) = (Uuid::new_v4(), Instant::now());
        let (first, second) = (memory.link(id), memory.link(id));
        memory.keep(id, Memory::default(), now);
        drop(first);
        assert_eq!(memory.standing(now).len(), 1);
        drop(second);
        assert!(memory.standing(now).is_empty());
    }
}
