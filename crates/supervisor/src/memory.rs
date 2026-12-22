//! The pod's memory, read from its cgroup v2 files and reported to the runtime (ADR 39). The runtime decides what to
//! do about it; this only reads and says when a reading is worth sending.

use std::path::Path;
use std::time::Instant;

use sloppod_protocol::link::{MEMORY_CHANGE, MEMORY_REPORT_EVERY, Memory, MemoryThresholds};

/// Where the container's own cgroup is mounted, with a private cgroup namespace as containerd gives it.
pub const CGROUP: &str = "/sys/fs/cgroup";

/// This run of the supervisor, which is its container's entrypoint: a new one is a new container, with new counts.
static CONTAINER: std::sync::LazyLock<uuid::Uuid> = std::sync::LazyLock::new(uuid::Uuid::new_v4);

/// Reads the cgroup at `dir`; `None` where it isn't cgroup v2, has no memory controller, or a file a reading needs
/// couldn't be read: a reading with zeros for what wasn't read would look like a change.
pub async fn read(dir: &Path) -> Option<Memory> {
    let file = async |name: &str| tokio::fs::read_to_string(dir.join(name)).await.ok();
    let mut memory = Memory {
        current: file("memory.current").await?.trim().parse().ok()?,
        limit: parse_max(&file("memory.max").await?),
        container: Some(*CONTAINER),
        ..Default::default()
    };
    parse_stat(&file("memory.stat").await?, &mut memory);
    parse_events(&file("memory.events").await?, &mut memory);
    // Missing, or unreadable, where the kernel has PSI off.
    if let Some(pressure) = file("memory.pressure").await {
        (memory.pressure_some, memory.pressure_full) = parse_pressure(&pressure);
    }
    Some(memory)
}

fn parse_max(max: &str) -> Option<u64> {
    match max.trim() {
        "max" => None,
        n => n.parse().ok(),
    }
}

fn keyed(text: &str) -> impl Iterator<Item = (&str, u64)> {
    text.lines().filter_map(|line| {
        let (key, value) = line.split_once(' ')?;
        Some((key, value.trim().parse().ok()?))
    })
}

fn parse_stat(stat: &str, memory: &mut Memory) {
    for (key, value) in keyed(stat) {
        match key {
            "anon" => memory.anon = value,
            "file" => memory.file = value,
            "shmem" => memory.shmem = value,
            "kernel" => memory.kernel = value,
            _ => {}
        }
    }
}

fn parse_events(events: &str, memory: &mut Memory) {
    for (key, value) in keyed(events) {
        match key {
            "max" => memory.events_max = value,
            "oom" => memory.events_oom = value,
            "oom_kill" => memory.events_oom_kill = value,
            _ => {}
        }
    }
}

/// `some` and `full` `avg10` from `memory.pressure`, e.g. `some avg10=0.00 avg60=0.00 avg300=0.00 total=0`.
fn parse_pressure(pressure: &str) -> (Option<f64>, Option<f64>) {
    let avg10 = |kind: &str| {
        pressure.lines().find_map(|line| {
            let rest = line.strip_prefix(kind)?.strip_prefix(' ')?;
            rest.split(' ')
                .find_map(|field| field.strip_prefix("avg10="))?
                .parse()
                .ok()
        })
    };
    (avg10("some"), avg10("full"))
}

/// Decides which readings are sent: what changed enough since the last one sent, or the first after
/// [`MEMORY_REPORT_EVERY`].
#[derive(Debug, Default)]
pub struct Reporter {
    sent: Option<(Memory, Instant)>,
    thresholds: Option<MemoryThresholds>,
}

impl Reporter {
    /// A new link: the runtime may say other thresholds, and hasn't heard the last reading.
    pub fn linked(&mut self, thresholds: Option<MemoryThresholds>) {
        self.thresholds = thresholds;
        self.sent = None;
    }

    /// Whether `reading`, taken at `now`, is to be sent; if so, it's taken as sent.
    pub fn report(&mut self, reading: &Memory, now: Instant) -> bool {
        let due = match &self.sent {
            None => true,
            Some((sent, at)) => {
                now.duration_since(*at) >= MEMORY_REPORT_EVERY
                    || reading.used().abs_diff(sent.used()) >= MEMORY_CHANGE
                    || reading.limit != sent.limit
                    || reading.events_oom > sent.events_oom
                    || reading.events_oom_kill > sent.events_oom_kill
                    || self.thresholds.is_some_and(|t| crossed(t, sent, reading))
            }
        };
        if due {
            self.sent = Some((reading.clone(), now));
        }
        due
    }
}

/// Whether use went across `grow_at` of the limit, or pressure across its threshold, either way.
fn crossed(thresholds: MemoryThresholds, before: &Memory, after: &Memory) -> bool {
    let over_limit = |m: &Memory| {
        m.limit
            .is_some_and(|limit| m.used() as f64 >= thresholds.grow_at * limit as f64)
    };
    let pressed = |m: &Memory| m.pressure_some.is_some_and(|p| p >= thresholds.pressure);
    over_limit(before) != over_limit(after) || pressed(before) != pressed(after)
}

/// How often to read: a timer that skips the reads it missed rather than catching up.
pub fn interval() -> tokio::time::Interval {
    let mut every = tokio::time::interval(sloppod_protocol::link::MEMORY_READ_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    every
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    const GIB: u64 = 1 << 30;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("memory-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn reads_a_cgroup() {
        let dir = scratch();
        let write =
            |name: &str, content: &str| std::fs::write(dir.as_path().join(name), content).unwrap();
        write("memory.current", "4294967296\n");
        write("memory.max", "4294967296\n");
        write(
            "memory.stat",
            "anon 1073741824\nfile 3221225472\nkernel 52428800\nkernel_stack 1\nshmem 1048576\nfile_mapped 7\n",
        );
        write(
            "memory.pressure",
            "some avg10=12.50 avg60=3.00 avg300=1.00 total=1234\nfull avg10=0.75 avg60=0.10 avg300=0.00 total=99\n",
        );
        write(
            "memory.events",
            "low 0\nhigh 0\nmax 75\noom 1\noom_kill 2\noom_group_kill 0\n",
        );
        let memory = read(dir.as_path()).await.unwrap();
        assert_eq!(
            memory,
            Memory {
                limit: Some(4 * GIB),
                current: 4 * GIB,
                anon: GIB,
                file: 3 * GIB,
                shmem: 1 << 20,
                kernel: 50 << 20,
                pressure_some: Some(12.5),
                pressure_full: Some(0.75),
                events_max: 75,
                events_oom: 1,
                events_oom_kill: 2,
                container: Some(*CONTAINER),
            }
        );
        assert_eq!(memory.used(), GIB + (1 << 20));
    }

    #[tokio::test]
    async fn reads_a_cgroup_without_a_limit_or_psi() {
        let dir = scratch();
        std::fs::write(dir.as_path().join("memory.current"), "1024\n").unwrap();
        std::fs::write(dir.as_path().join("memory.max"), "max\n").unwrap();
        std::fs::write(dir.as_path().join("memory.stat"), "anon 0\n").unwrap();
        std::fs::write(dir.as_path().join("memory.events"), "oom 0\n").unwrap();
        let memory = read(dir.as_path()).await.unwrap();
        assert_eq!(memory.limit, None);
        assert_eq!(memory.current, 1024);
        assert_eq!(memory.pressure_some, None);
    }

    #[tokio::test]
    async fn reads_nothing_without_cgroup_v2() {
        let dir = scratch();
        assert_eq!(read(dir.as_path()).await, None);
        // Nor with a file it needs missing, whose zeros would look like a change.
        std::fs::write(dir.as_path().join("memory.current"), "1024\n").unwrap();
        std::fs::write(dir.as_path().join("memory.max"), "max\n").unwrap();
        std::fs::write(dir.as_path().join("memory.stat"), "anon 0\n").unwrap();
        assert_eq!(read(dir.as_path()).await, None);
    }

    fn reading(used: u64) -> Memory {
        Memory {
            limit: Some(GIB),
            current: used,
            ..Default::default()
        }
    }

    #[test]
    fn reports_the_first_reading_then_changes_and_every_while() {
        let mut reporter = Reporter::default();
        let start = Instant::now();
        assert!(reporter.report(&reading(100 << 20), start));
        assert!(!reporter.report(&reading(150 << 20), start + Duration::from_secs(1)));
        assert!(reporter.report(&reading(164 << 20), start + Duration::from_secs(2)));
        // Down as well as up.
        assert!(reporter.report(&reading(90 << 20), start + Duration::from_secs(3)));
        assert!(!reporter.report(&reading(90 << 20), start + Duration::from_secs(32)));
        assert!(reporter.report(&reading(90 << 20), start + Duration::from_secs(33)));
    }

    #[test]
    fn reports_a_new_limit_and_new_ooms_at_once() {
        let mut reporter = Reporter::default();
        let now = Instant::now();
        assert!(reporter.report(&reading(0), now));
        let resized = Memory {
            limit: Some(2 * GIB),
            ..reading(0)
        };
        assert!(reporter.report(&resized, now));
        let oom = Memory {
            events_oom: 1,
            ..resized.clone()
        };
        assert!(reporter.report(&oom, now));
        let killed = Memory {
            events_oom_kill: 1,
            ..oom.clone()
        };
        assert!(reporter.report(&killed, now));
        // Page cache reclaimed at the limit isn't news.
        let reclaimed = Memory {
            events_max: 200,
            ..killed
        };
        assert!(!reporter.report(&reclaimed, now));
    }

    #[test]
    fn reports_crossing_a_threshold_however_small_the_change() {
        let mut reporter = Reporter::default();
        reporter.linked(Some(MemoryThresholds {
            grow_at: 0.7,
            pressure: 10.0,
        }));
        let now = Instant::now();
        let at = (0.7 * GIB as f64).ceil() as u64;
        assert!(reporter.report(&reading(at - (1 << 20)), now));
        assert!(reporter.report(&reading(at), now));
        assert!(!reporter.report(&reading(at + (1 << 20)), now));
        assert!(reporter.report(&reading(at - (1 << 20)), now));
        let pressed = Memory {
            pressure_some: Some(10.0),
            ..reading(at - (1 << 20))
        };
        assert!(reporter.report(&pressed, now));
        assert!(!reporter.report(&pressed, now));
    }

    #[test]
    fn without_thresholds_a_small_crossing_waits() {
        let mut reporter = Reporter::default();
        let now = Instant::now();
        let at = (0.7 * GIB as f64).ceil() as u64;
        assert!(reporter.report(&reading(at - (1 << 20)), now));
        assert!(!reporter.report(&reading(at), now));
    }

    #[test]
    fn a_new_link_hears_the_next_reading() {
        let mut reporter = Reporter::default();
        let now = Instant::now();
        assert!(reporter.report(&reading(0), now));
        reporter.linked(None);
        assert!(reporter.report(&reading(0), now));
    }
}
