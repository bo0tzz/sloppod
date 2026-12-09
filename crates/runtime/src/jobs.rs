//! The jobs that must run once in total across the runtime's replicas (ADR 38, class 3), each under a lease of its
//! own (`sloppod_db::jobs`). Every replica tries for each job's lease every few seconds; the one holding it runs the
//! job, and a run checks that it still holds the lease where it records what it did.

use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use sloppod_db::jobs;
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::AppState;

pub use sloppod_db::jobs::{Job, Lease};

/// How often a replica tries for a job's lease: how soon a job moves once its holder is dead or has released it.
pub const TAKE_EVERY: Duration = Duration::from_secs(10);

/// The lease on `job` this replica holds, its own or a free one it takes now.
pub async fn take(db: &PgPool, replica: Uuid, job: Job) -> Option<Lease> {
    Lease::take(db, replica, job).await
}

/// Releases this replica's leases as it drains, so the others take its jobs at once rather than when its heartbeat
/// ages. A run of its still going finds its lease gone where it records.
pub async fn release(db: &PgPool, replica: Uuid) {
    match tokio::time::timeout(Duration::from_secs(3), jobs::release(db, replica)).await {
        Ok(Ok(released)) => tracing::info!(released, "released the replica's job leases"),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "releasing the replica's job leases; they lapse with it")
        }
        Err(_) => {
            tracing::warn!("releasing the replica's job leases timed out; they lapse with it")
        }
    }
}

/// When one replica runs a job: on taking its lease, then every `period` while it holds it (only on taking it, without
/// one). A run that failed is tried again at the next try for the lease, under the same lease.
pub struct Schedule {
    job: Job,
    period: Option<Duration>,
    held: Option<i64>,
    failed: bool,
    next: Instant,
}

impl Schedule {
    pub fn new(job: Job, period: Option<Duration>) -> Self {
        Self {
            job,
            period,
            held: None,
            failed: false,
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
        let lease = match Lease::try_take(db, replica, self.job).await {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                self.held = None;
                return None;
            }
            // Not known either way: the epoch it last held is kept, so the same lease found again isn't taken anew.
            Err(e) => {
                tracing::warn!(job = self.job.name(), error = %e, "taking a job's lease");
                return None;
            }
        };
        let now = Instant::now();
        let taken = self.held != Some(lease.epoch);
        let due = taken || self.failed || self.period.is_some_and(|_| now >= self.next);
        self.held = Some(lease.epoch);
        if !due {
            return None;
        }
        self.next = now + self.period.unwrap_or_default();
        Some(lease)
    }

    /// Says how the run it gave last went: one that failed is due again.
    pub fn finished(&mut self, done: bool) {
        self.failed = !done;
    }
}

/// The job runs this replica has going, so it can stop them before it releases their leases (ADR 38: stopping by
/// choice has no overlap with the replica that takes over).
pub struct Runs {
    stop: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for Runs {
    fn default() -> Self {
        Self {
            stop: watch::channel(false).0,
            tasks: Mutex::default(),
        }
    }
}

/// This process's job runs.
pub static RUNS: LazyLock<Runs> = LazyLock::new(Runs::default);

impl Runs {
    /// Runs `run` on whichever replica holds `schedule`'s job, as the schedule says, until the runs are stopped. `run`
    /// says whether it did what it had to; one that didn't is tried again.
    pub fn spawn<F, Fut>(&self, db: PgPool, replica: Uuid, mut schedule: Schedule, run: F)
    where
        F: Fn(Lease) -> Fut + Send + 'static,
        Fut: Future<Output = bool> + Send,
    {
        let mut stop = self.stop.subscribe();
        let task = tokio::spawn(async move {
            let every = schedule.period.map_or(TAKE_EVERY, |p| p.min(TAKE_EVERY));
            let mut ticks = tokio::time::interval(every);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = ticks.tick() => {}
                    () = stopped(&mut stop) => return,
                }
                if *stop.borrow() {
                    return;
                }
                let Some(lease) = schedule.due(&db, replica).await else {
                    continue;
                };
                // Asked again after the wait for the lease: a stop that came meanwhile starts nothing.
                if *stop.borrow() {
                    return;
                }
                // Not cancelled by a stop: a run part way through changing a session (a park) gets to finish it.
                schedule.finished(run(lease).await);
            }
        });
        self.tasks.lock().unwrap().push(task);
    }

    /// Stops the runs: none starts again, and those going finish. Waits for them, for up to `within`; says whether they
    /// all finished in that time.
    pub async fn stop(&self, within: Duration) -> bool {
        self.stop.send_replace(true);
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        tokio::time::timeout(within, futures::future::join_all(tasks))
            .await
            .is_ok()
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Runs `run` every `period` on whichever replica holds `job`'s lease, and on taking it.
pub fn every<F, Fut>(state: &AppState, job: Job, period: Duration, run: F)
where
    F: Fn(AppState, Lease) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let held = state.clone();
    RUNS.spawn(
        state.db.clone(),
        state.replica,
        Schedule::new(job, Some(period)),
        move |lease| {
            let run = run(held.clone(), lease);
            async move {
                run.await;
                true
            }
        },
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
    async fn pass(db: &PgPool, schedules: &mut [(Uuid, Vec<Schedule>)]) -> HashMap<Job, Vec<Uuid>> {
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
            assert!(
                !lease.current().await,
                "{:?} on the lapsed holder",
                lease.job
            );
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
        assert!(
            schedule.due(&db, a).await.is_none(),
            "not again within its period"
        );
        let epoch = take(&db, a, Job::Listener).await.unwrap().epoch;
        let mut listener = Schedule::ran(Job::Listener, None, epoch);
        assert!(
            listener.due(&db, a).await.is_none(),
            "startup wrote it already"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_run_that_failed_is_tried_again_under_the_same_lease(db: PgPool) {
        let a = replica(&db).await;
        let mut listener = Schedule::new(Job::Listener, None);
        let first = listener.due(&db, a).await.unwrap();
        listener.finished(false);
        let again = listener.due(&db, a).await.expect("tried again");
        assert_eq!(again.epoch, first.epoch);
        listener.finished(true);
        assert!(
            listener.due(&db, a).await.is_none(),
            "written once it worked"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn stopping_lets_the_run_going_finish_and_starts_no_more(db: PgPool) {
        let a = replica(&db).await;
        let runs = Runs::default();
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (running, mut first) = tokio::sync::mpsc::channel::<()>(1);
        let finish = std::sync::Arc::new(tokio::sync::Notify::new());
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let (started, finish, finished) = (started.clone(), finish.clone(), finished.clone());
            let schedule = Schedule::new(Job::Room, Some(Duration::from_secs(1)));
            runs.spawn(db.clone(), a, schedule, move |_| {
                let (started, running, finish, finished) = (
                    started.clone(),
                    running.clone(),
                    finish.clone(),
                    finished.clone(),
                );
                async move {
                    started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = running.send(()).await;
                    finish.notified().await;
                    finished.store(true, std::sync::atomic::Ordering::SeqCst);
                    true
                }
            });
        }
        first.recv().await.unwrap();
        let stopping = tokio::spawn(async move { runs.stop(Duration::from_secs(10)).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!stopping.is_finished(), "it waits for the run going");
        finish.notify_one();
        assert!(stopping.await.unwrap(), "the run finished in time");
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "not cancelled"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "none started after"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn stopping_says_when_a_run_outlasts_it(db: PgPool) {
        let a = replica(&db).await;
        let runs = Runs::default();
        let (running, mut first) = tokio::sync::mpsc::channel::<()>(1);
        let schedule = Schedule::new(Job::Room, Some(Duration::from_secs(1)));
        runs.spawn(db.clone(), a, schedule, move |_| {
            let running = running.clone();
            async move {
                let _ = running.send(()).await;
                std::future::pending::<bool>().await
            }
        });
        first.recv().await.unwrap();
        assert!(!runs.stop(Duration::from_millis(200)).await);
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_stop_while_waiting_for_the_lease_starts_nothing(db: PgPool) {
        let a = replica(&db).await;
        // Holds back claims, so the run's schedule waits for its lease.
        let mut claims = db.begin().await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(hashtextextended('sloppod.job_leases', 0))")
            .execute(&mut *claims)
            .await
            .unwrap();
        let runs = std::sync::Arc::new(Runs::default());
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let started = started.clone();
            let schedule = Schedule::new(Job::Room, Some(Duration::from_secs(1)));
            runs.spawn(db.clone(), a, schedule, move |_| {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { true }
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let stopping = {
            let runs = runs.clone();
            tokio::spawn(async move { runs.stop(Duration::from_secs(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        claims.commit().await.unwrap();
        assert!(stopping.await.unwrap());
        assert!(take(&db, a, Job::Room).await.is_some(), "it got the lease");
        assert_eq!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "but ran nothing"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_lookup_that_failed_doesnt_make_the_same_lease_new(db: PgPool) {
        let a = replica(&db).await;
        let mut listener = Schedule::new(Job::Listener, None);
        assert!(listener.due(&db, a).await.is_some());
        listener.finished(true);
        let down = sqlx::postgres::PgPoolOptions::new()
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        down.close().await;
        assert!(listener.due(&down, a).await.is_none());
        assert!(
            listener.due(&db, a).await.is_none(),
            "the lease it held all along, written already"
        );
    }
}
