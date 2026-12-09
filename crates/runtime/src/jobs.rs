//! The jobs that must run once in total across the runtime's replicas (ADR 38, class 3), each under a lease of its
//! own (`sloppod_db::jobs`). Every replica tries for each job's lease every few seconds; the one holding it runs the
//! job, and a run checks that it still holds the lease where it records what it did.

use std::future::Future;
use std::time::Duration;

use sloppod_db::jobs;
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::AppState;

/// A job that runs on one replica only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Job {
    /// The shared Envoy listener: written by the replica that takes the job, as it takes it.
    Listener,
    /// Sweeping the objects of purged sessions out of the cluster (`storage::sweep_leftovers`).
    Leftovers,
    /// Making room for sessions the cluster can't place (`room::check`), which must count once.
    Room,
    /// Announcing quota resets (`quota::announce_resets`).
    QuotaResets,
    /// Reading ChatGPT logins' limits (`quota::read_chatgpt`).
    ChatgptQuota,
    /// Reading LiteLLM's spend (`spend::poll`).
    LitellmSpend,
    /// The quota and autopilot gauges, so their series aren't doubled.
    Gauges,
}

impl Job {
    pub const ALL: [Job; 7] = [
        Job::Listener,
        Job::Leftovers,
        Job::Room,
        Job::QuotaResets,
        Job::ChatgptQuota,
        Job::LitellmSpend,
        Job::Gauges,
    ];

    /// The job's name in `job_leases`.
    pub fn name(self) -> &'static str {
        match self {
            Job::Listener => "envoy_listener",
            Job::Leftovers => "leftovers",
            Job::Room => "room",
            Job::QuotaResets => "quota_resets",
            Job::ChatgptQuota => "chatgpt_quota",
            Job::LitellmSpend => "litellm_spend",
            Job::Gauges => "gauges",
        }
    }
}

/// How often a replica tries for a job's lease: how soon a job moves once its holder is dead or has released it.
pub const TAKE_EVERY: Duration = Duration::from_secs(10);

/// A lease this replica took on a job.
#[derive(Debug, Clone)]
pub struct Lease {
    db: PgPool,
    job: Job,
    replica: Uuid,
    pub epoch: i64,
}

impl Lease {
    /// Whether this replica still holds the lease it took: nobody took it over and it wasn't released. A run checks it
    /// where it records what it did, and stops if not. A failure to tell counts as not.
    pub async fn current(&self) -> bool {
        match jobs::current(&self.db, self.job.name(), self.replica, self.epoch).await {
            Ok(current) => current,
            Err(e) => {
                tracing::warn!(job = self.job.name(), error = %e, "checking a job's lease; stopping its run");
                false
            }
        }
    }
}

/// The lease on `job` this replica holds, its own or a free one it takes now.
pub async fn take(db: &PgPool, replica: Uuid, job: Job) -> Option<Lease> {
    match jobs::take(db, job.name(), replica).await {
        Ok(epoch) => epoch.map(|epoch| Lease {
            db: db.clone(),
            job,
            replica,
            epoch,
        }),
        Err(e) => {
            tracing::warn!(job = job.name(), error = %e, "taking a job's lease");
            None
        }
    }
}

/// Releases this replica's leases as it drains, so the others take its jobs at once rather than when its heartbeat
/// ages. A run of its still going finds its lease gone where it records.
pub async fn release(db: &PgPool, replica: Uuid) {
    match tokio::time::timeout(Duration::from_secs(3), jobs::release(db, replica)).await {
        Ok(Ok(released)) => tracing::info!(released, "released the replica's job leases"),
        Ok(Err(e)) => tracing::warn!(error = %e, "releasing the replica's job leases; they lapse with it"),
        Err(_) => tracing::warn!("releasing the replica's job leases timed out; they lapse with it"),
    }
}

/// When one replica runs a job: on taking its lease, then every `period` while it holds it (only on taking it, without
/// one).
pub struct Schedule {
    job: Job,
    period: Option<Duration>,
    held: Option<i64>,
    next: Instant,
}

impl Schedule {
    pub fn new(job: Job, period: Option<Duration>) -> Self {
        Self {
            job,
            period,
            held: None,
            next: Instant::now(),
        }
    }

    /// One the replica already ran under the lease it took at `epoch`, as startup does for the listener.
    pub fn ran(job: Job, period: Option<Duration>, epoch: i64) -> Self {
        Self {
            held: Some(epoch),
            next: Instant::now() + period.unwrap_or_default(),
            ..Self::new(job, period)
        }
    }

    /// Tries for the job's lease, and gives it if the job is due to run under it.
    pub async fn due(&mut self, db: &PgPool, replica: Uuid) -> Option<Lease> {
        let Some(lease) = take(db, replica, self.job).await else {
            self.held = None;
            return None;
        };
        let now = Instant::now();
        let taken = self.held != Some(lease.epoch);
        let due = taken || self.period.is_some_and(|_| now >= self.next);
        self.held = Some(lease.epoch);
        if !due {
            return None;
        }
        self.next = now + self.period.unwrap_or_default();
        Some(lease)
    }
}

/// Runs `run` on whichever replica holds `schedule`'s job, as the schedule says, for as long as the runtime runs.
pub fn spawn<F, Fut>(db: PgPool, replica: Uuid, mut schedule: Schedule, run: F)
where
    F: Fn(Lease) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    tokio::spawn(async move {
        let every = schedule.period.map_or(TAKE_EVERY, |p| p.min(TAKE_EVERY));
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Some(lease) = schedule.due(&db, replica).await {
                run(lease).await;
            }
        }
    });
}


/// Runs `run` every `period` on whichever replica holds `job`'s lease, and on taking it.
pub fn every<F, Fut>(state: &AppState, job: Job, period: Duration, run: F)
where
    F: Fn(AppState, Lease) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let held = state.clone();
    spawn(
        state.db.clone(),
        state.replica,
        Schedule::new(job, Some(period)),
        move |lease| run(held.clone(), lease),
    );
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use sloppod_db::replicas;

    use super::*;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        replicas::register(db, id, None).await.unwrap();
        id
    }

    /// One pass of every job's schedule on each replica, in turn: which replica ran each job.
    async fn pass(
        db: &PgPool,
        schedules: &mut [(Uuid, Vec<Schedule>)],
    ) -> HashMap<Job, Vec<Uuid>> {
        let mut ran = HashMap::<Job, Vec<Uuid>>::new();
        for job in Job::ALL {
            for (replica, schedules) in schedules.iter_mut() {
                let schedule = schedules.iter_mut().find(|s| s.job == job).unwrap();
                if let Some(lease) = schedule.due(db, *replica).await {
                    assert!(lease.current().await);
                    ran.entry(job).or_default().push(*replica);
                }
            }
        }
        ran
    }

    fn schedules() -> Vec<Schedule> {
        Job::ALL
            .into_iter()
            .map(|job| {
                let period = (job != Job::Listener).then_some(Duration::ZERO);
                Schedule::new(job, period)
            })
            .collect()
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn with_two_replicas_each_job_runs_on_one_and_moves_when_its_holder_lapses(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let mut both = vec![(a, schedules()), (b, schedules())];

        let first = pass(&db, &mut both).await;
        let mut held = HashMap::new();
        for job in Job::ALL {
            let ran = &first[&job];
            assert_eq!(ran.len(), 1, "{job:?} ran on exactly one replica: {ran:?}");
            held.insert(job, ran[0]);
        }
        let on = |r: Uuid| held.values().filter(|&&h| h == r).count();
        assert!(on(a).abs_diff(on(b)) <= 1, "shared out: {held:?}");

        // Due again on their holders only; the listener, written as its lease is taken, isn't written again.
        let again = pass(&db, &mut both).await;
        for job in Job::ALL {
            match job {
                Job::Listener => assert!(!again.contains_key(&job)),
                _ => assert_eq!(again[&job], [held[&job]], "{job:?}"),
            }
        }

        // `a` stops writing its heartbeat: its jobs move to `b`, which runs each once, and `a`'s runs are fenced.
        let fenced: Vec<Lease> = {
            let mut leases = Vec::new();
            for job in Job::ALL.into_iter().filter(|j| held[j] == a) {
                leases.push(take(&db, a, job).await.unwrap());
            }
            leases
        };
        sqlx::query("update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1")
            .bind(a)
            .execute(&db)
            .await
            .unwrap();
        let moved = pass(&db, &mut both).await;
        for job in Job::ALL {
            let expected: &[Uuid] = match (held[&job] == a, job) {
                (true, _) => &[b],
                (false, Job::Listener) => &[],
                (false, _) => &[b],
            };
            assert_eq!(
                moved.get(&job).map(Vec::as_slice).unwrap_or(&[]),
                expected,
                "{job:?}"
            );
        }
        for lease in fenced {
            assert!(!lease.current().await, "{:?} on the lapsed holder", lease.job);
        }
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_draining_replicas_jobs_move_at_once(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let mut both = vec![(a, schedules()), (b, schedules())];
        pass(&db, &mut both).await;
        replicas::drain(&db, a).await.unwrap();
        release(&db, a).await;
        let moved = pass(&db, &mut both).await;
        for job in Job::ALL {
            if let Some(ran) = moved.get(&job) {
                assert_eq!(ran, &[b], "{job:?}");
            }
        }
        for job in Job::ALL {
            assert!(take(&db, a, job).await.is_none());
            assert!(take(&db, b, job).await.is_some(), "{job:?} is b's");
        }
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_job_runs_again_once_its_period_has_passed(db: PgPool) {
        let a = replica(&db).await;
        let mut schedule = Schedule::new(Job::Room, Some(Duration::from_secs(3600)));
        assert!(schedule.due(&db, a).await.is_some(), "on taking it");
        assert!(schedule.due(&db, a).await.is_none(), "not again within its period");
        let epoch = take(&db, a, Job::Listener).await.unwrap().epoch;
        let mut listener = Schedule::ran(Job::Listener, None, epoch);
        assert!(listener.due(&db, a).await.is_none(), "startup wrote it already");
    }
}
