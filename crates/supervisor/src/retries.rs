//! Preparing the pod again after it failed, on the same link: sooner when an attempt got further than any before or
//! the runtime asks (a user's message), later each time it gets no further, up to [`LONGEST`].

use std::time::Duration;
use tokio::time::Instant;

/// The wait after a failure that got further than any before.
pub const FIRST: Duration = Duration::from_secs(5);
/// The longest wait between attempts.
pub const LONGEST: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub struct Retries {
    /// How many stages the furthest failed attempt got through.
    furthest: Option<usize>,
    /// The wait after the last failure.
    delay: Option<Duration>,
    /// When the next attempt is due.
    due: Option<Instant>,
}

impl Retries {
    /// Notes an attempt that failed after `progress` stages; how long until the next one.
    pub fn failed(&mut self, progress: usize, now: Instant) -> Duration {
        let further = self.furthest.is_none_or(|furthest| progress > furthest);
        let delay = match self.delay {
            Some(delay) if !further => (delay * 2).min(LONGEST),
            _ => FIRST,
        };
        if further {
            self.furthest = Some(progress);
        }
        self.delay = Some(delay);
        self.due = Some(now + delay);
        delay
    }

    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// Asked to try now: the next failure waits the shortest time again.
    pub fn now(&mut self) {
        self.delay = None;
        self.due = None;
    }

    /// When the next attempt is due, while one failed.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }
}

/// The status while waiting `remaining` to try again.
pub fn waiting(remaining: Duration) -> String {
    format!(
        "preparing the pod failed; trying again in {}",
        in_words(remaining)
    )
}

fn in_words(remaining: Duration) -> String {
    let secs = remaining.as_secs_f64().ceil() as u64;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{} min", secs.div_ceil(60))
    }
}

/// How long until what [`waiting`] says of `remaining` changes, at the next whole minute down.
pub fn until_told(remaining: Duration) -> Duration {
    let secs = remaining.as_secs_f64().ceil() as u64;
    if secs <= 60 {
        return remaining;
    }
    remaining.saturating_sub(Duration::from_secs((secs.div_ceil(60) - 1) * 60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_each_time_no_further() {
        let now = Instant::now();
        let mut retries = Retries::default();
        let waits: Vec<u64> = (0..9).map(|_| retries.failed(2, now).as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        assert_eq!(retries.due(), Some(now + LONGEST));
    }

    #[test]
    fn getting_further_waits_the_shortest_again() {
        let now = Instant::now();
        let mut retries = Retries::default();
        for _ in 0..4 {
            retries.failed(2, now);
        }
        assert_eq!(retries.failed(3, now), FIRST);
        assert_eq!(retries.failed(3, now), FIRST * 2);
        // Less far than before isn't further.
        assert_eq!(retries.failed(1, now), FIRST * 4);
    }

    #[test]
    fn asked_to_try_now_or_succeeding_starts_over() {
        let now = Instant::now();
        let mut retries = Retries::default();
        for _ in 0..4 {
            retries.failed(2, now);
        }
        retries.now();
        assert_eq!(retries.due(), None);
        assert_eq!(retries.failed(2, now), FIRST);
        retries.succeeded();
        assert_eq!(retries.due(), None);
        assert_eq!(retries.failed(0, now), FIRST);
    }

    #[test]
    fn says_when_in_whole_minutes() {
        assert_eq!(
            waiting(Duration::from_secs(300)),
            "preparing the pod failed; trying again in 5 min"
        );
        assert_eq!(in_words(Duration::from_millis(4200)), "5s");
        assert_eq!(in_words(Duration::from_secs(61)), "2 min");
        assert_eq!(
            until_told(Duration::from_secs(300)),
            Duration::from_secs(60)
        );
        assert_eq!(until_told(Duration::from_secs(80)), Duration::from_secs(20));
        assert_eq!(until_told(Duration::from_secs(60)), Duration::from_secs(60));
        assert_eq!(until_told(Duration::from_secs(5)), Duration::from_secs(5));
    }
}
