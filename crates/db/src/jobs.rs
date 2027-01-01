//! Leases of the jobs that must run once in total across the runtime's replicas (ADR 38, class 3). A lease is held by
//! a replica while that replica is alive; a claim adds one to its epoch, which a run checks where it records what it
//! did, so a run that paused past its lease records nothing.

use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::replicas::{self, DEAD_AFTER};

/// A job that runs on one replica only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Job {
    /// The shared Envoy listener: written by the replica that takes the job, as it takes it.
    Listener,
    /// Sweeping the objects of purged sessions out of the cluster (`storage::sweep_leftovers`).
    Leftovers,
    /// Making room for sessions the cluster can't place (`room::check`), which must count once.
    Room,
    /// Reading ChatGPT logins' limits (`quota::read_chatgpt`).
    ChatgptQuota,
    /// Reading LiteLLM's spend (`spend::poll`).
    LitellmSpend,
    /// The quota and autopilot gauges, so their series aren't doubled.
    Gauges,
    /// Sweeping the copies of shown files whose record has gone (`shown::Shown::sweep`).
    ShownCopies,
    /// Moving transcript files' tails onto the blob store (`transcripts::sweep`).
    Transcripts,
    /// Reading the owners' GitHub and Forgejo tokens' reach again (`Credentials::refresh_repository_tokens`).
    GithubTokens,
    /// Following the issues and pull requests work items link to, and sweeping for issues no item links
    /// (`work::poll`): GitHub reads that every replica would make alike.
    WorkPoll,
    /// Following what moved under undecided proposals (`proposals::follow_undecided`), for the same reason.
    UndecidedProposals,
    /// Renewing the tool store's kept locks before they age (`tool_store::renew`), one installer run at a time.
    ToolLocks,
}

impl Job {
    pub const ALL: [Job; 12] = [
        Job::Listener,
        Job::Leftovers,
        Job::Room,
        Job::ChatgptQuota,
        Job::LitellmSpend,
        Job::Gauges,
        Job::ShownCopies,
        Job::Transcripts,
        Job::GithubTokens,
        Job::WorkPoll,
        Job::UndecidedProposals,
        Job::ToolLocks,
    ];

    /// The job's name in `job_leases`.
    pub fn name(self) -> &'static str {
        match self {
            Job::Listener => "envoy_listener",
            Job::Leftovers => "leftovers",
            Job::Room => "room",
            Job::ChatgptQuota => "chatgpt_quota",
            Job::LitellmSpend => "litellm_spend",
            Job::Gauges => "gauges",
            Job::ShownCopies => "shown_copies",
            Job::Transcripts => "transcripts",
            Job::GithubTokens => "github_tokens",
            Job::WorkPoll => "work_poll",
            Job::UndecidedProposals => "undecided_proposals",
            Job::ToolLocks => "tool_locks",
        }
    }
}

/// A lease a replica took on a job.
#[derive(Debug, Clone)]
pub struct Lease {
    db: PgPool,
    pub job: Job,
    replica: Uuid,
    pub epoch: i64,
}

impl Lease {
    /// The lease on `job` that `replica` holds, its own or a free one it takes now ([`take`]). A failure is logged, and
    /// counts as not holding it.
    pub async fn take(db: &PgPool, replica: Uuid, job: Job) -> Option<Self> {
        match Self::try_take(db, replica, job).await {
            Ok(lease) => lease,
            Err(e) => {
                tracing::warn!(job = job.name(), error = %e, "taking a job's lease");
                None
            }
        }
    }

    /// [`Lease::take`], telling a failure from not holding it.
    pub async fn try_take(db: &PgPool, replica: Uuid, job: Job) -> sqlx::Result<Option<Self>> {
        Ok(take(db, job.name(), replica).await?.map(|epoch| Self {
            db: db.clone(),
            job,
            replica,
            epoch,
        }))
    }

    /// Whether the replica still holds the lease it took: nobody took it over and it wasn't released. A run checks it
    /// where it records what it did, and stops if not. A failure to tell counts as not.
    pub async fn current(&self) -> bool {
        match self.check().await {
            Ok(current) => current,
            Err(e) => {
                tracing::warn!(job = self.job.name(), error = %e, "checking a job's lease; stopping its run");
                false
            }
        }
    }

    /// [`Lease::current`], telling a failure from not holding it.
    pub async fn check(&self) -> sqlx::Result<bool> {
        current(&self.db, self.job.name(), self.replica, self.epoch).await
    }

    /// Inside a transaction that records what a run did: whether the replica still holds the lease, holding it until
    /// the transaction ends, so nobody can take it over or release it in between. The run records nothing if not.
    pub async fn fence(&self, tx: &mut sqlx::PgConnection) -> sqlx::Result<bool> {
        let held: Option<i32> = sqlx::query_scalar(
            "select 1 from job_leases j join runtime_replicas r on r.id = j.replica_id
             where j.name = $1 and j.replica_id = $2 and j.epoch = $3
               and r.heartbeat_at > now() - make_interval(secs => $4)
             for share of j",
        )
        .bind(self.job.name())
        .bind(self.replica)
        .bind(self.epoch)
        .bind(DEAD_AFTER.as_secs_f64())
        .fetch_optional(tx)
        .await?;
        Ok(held.is_some())
    }

    /// Whether the replica holds the lease and is sure to for at least `ahead` ([`holds_for`]). A failure to tell counts
    /// as not.
    pub async fn holds_for(&self, ahead: std::time::Duration) -> bool {
        match holds_for(&self.db, self.job.name(), self.replica, self.epoch, ahead).await {
            Ok(holds) => holds,
            Err(e) => {
                tracing::warn!(job = self.job.name(), error = %e, "checking a job's lease");
                false
            }
        }
    }
}

/// The epoch of the lease on `job` that `replica` holds: its own, or a free one it claims now. A lease is free when it
/// was never taken, was released, or its replica is dead. The replica takes a free one only while it's alive, not
/// draining, and holds no more leases than any other live replica that isn't draining, so the jobs are shared out.
pub async fn take(db: &PgPool, job: &str, replica: Uuid) -> sqlx::Result<Option<i64>> {
    // Its own only while it counts as alive and isn't draining: one whose heartbeat lapsed runs nothing, whether or not
    // another has taken the lease yet; a draining one starts nothing new.
    let held: Option<i64> = sqlx::query_scalar(
        "select j.epoch from job_leases j join runtime_replicas r on r.id = j.replica_id
         where j.name = $1 and j.replica_id = $2 and not r.draining
           and r.heartbeat_at > now() - make_interval(secs => $3)",
    )
    .bind(job)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await?;
    if held.is_some() {
        return Ok(held);
    }
    // Claims for different jobs take turns, so replicas starting together each count the others' claims before
    // making their own; within one statement they would each see the same counts and all take one.
    let mut tx = db.begin().await?;
    // A run recording under the lease holds its row (`Lease::fence`), and a paused one can hold it long: the claim gives
    // up rather than wait, holding back every other claim, and is tried again.
    sqlx::query("set local lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('sloppod.job_leases', 0))")
        .execute(&mut *tx)
        .await?;
    let live = "not r.draining and r.heartbeat_at > now() - make_interval(secs => $3)";
    let claimed = sqlx::query_scalar(AssertSqlSafe(format!(
        "with fair as (
             select exists (select 1 from runtime_replicas r where r.id = $2 and {live})
                 and (select count(*) from job_leases where replica_id = $2)
                     <= coalesce((select min((select count(*) from job_leases j where j.replica_id = r.id))
                                  from runtime_replicas r where r.id <> $2 and {live}),
                                 9223372036854775807) as ok
         )
         insert into job_leases (name, replica_id, epoch)
         select $1, $2, 1 from fair where ok
         on conflict (name) do update
             set replica_id = excluded.replica_id, epoch = job_leases.epoch + 1, claimed_at = now()
             where {}
         returning epoch",
        replicas::lapsed("job_leases.replica_id", "$3")
    )))
    .bind(job)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(claimed)
}

/// Whether `replica` still holds the lease on `job` it took at `epoch`: nobody claimed it since, it wasn't released,
/// and the replica still counts as alive.
pub async fn current(db: &PgPool, job: &str, replica: Uuid, epoch: i64) -> sqlx::Result<bool> {
    holds_for(db, job, replica, epoch, std::time::Duration::ZERO).await
}

/// Whether `replica` holds the lease on `job` it took at `epoch` ([`current`]), and is sure to for at least `ahead`,
/// whatever happens to its heartbeat meanwhile: nobody can take it before its heartbeat is [`DEAD_AFTER`] old.
pub async fn holds_for(
    db: &PgPool,
    job: &str,
    replica: Uuid,
    epoch: i64,
    ahead: std::time::Duration,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from job_leases j join runtime_replicas r on r.id = j.replica_id
         where j.name = $1 and j.replica_id = $2 and j.epoch = $3
           and r.heartbeat_at > now() - make_interval(secs => $4))",
    )
    .bind(job)
    .bind(replica)
    .bind(epoch)
    .bind(DEAD_AFTER.saturating_sub(ahead).as_secs_f64())
    .fetch_one(db)
    .await
}

/// Releases every lease `replica` holds, as it drains, so the others take its jobs at once; says how many.
pub async fn release(db: &PgPool, replica: Uuid) -> sqlx::Result<u64> {
    let released = sqlx::query("update job_leases set replica_id = null where replica_id = $1")
        .bind(replica)
        .execute(db)
        .await?;
    Ok(released.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        replicas::register(db, id, None).await.unwrap();
        id
    }

    async fn lapse(db: &PgPool, id: Uuid) {
        sqlx::query("update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    async fn holder(db: &PgPool, job: &str) -> Option<Uuid> {
        sqlx::query_scalar("select replica_id from job_leases where name = $1")
            .bind(job)
            .fetch_optional(db)
            .await
            .unwrap()
            .flatten()
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_lease_is_held_by_one_replica_until_its_heartbeat_lapses(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        assert_eq!(take(&db, "room", a).await.unwrap(), Some(1));
        assert_eq!(
            take(&db, "room", a).await.unwrap(),
            Some(1),
            "its own, kept"
        );
        assert_eq!(take(&db, "room", b).await.unwrap(), None);
        assert!(current(&db, "room", a, 1).await.unwrap());

        lapse(&db, a).await;
        assert!(
            !current(&db, "room", a, 1).await.unwrap(),
            "a lapsed replica runs nothing"
        );
        assert_eq!(take(&db, "room", a).await.unwrap(), None);
        assert_eq!(take(&db, "room", b).await.unwrap(), Some(2));
        assert!(
            !current(&db, "room", a, 1).await.unwrap(),
            "a's run is fenced"
        );
        assert_eq!(take(&db, "room", a).await.unwrap(), None);

        // Back from its pause, it doesn't take the lease back from a live holder.
        replicas::heartbeat(&db, a).await.unwrap();
        assert_eq!(take(&db, "room", a).await.unwrap(), None);
        assert_eq!(holder(&db, "room").await, Some(b));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn free_jobs_are_shared_out(db: PgPool) {
        let (a, b, c) = (replica(&db).await, replica(&db).await, replica(&db).await);
        let jobs = ["j1", "j2", "j3", "j4", "j5", "j6"];
        // `a` tries for every job first, as if it started first: it takes one, then has to wait for the others.
        for job in jobs {
            for r in [a, b, c] {
                take(&db, job, r).await.unwrap();
            }
        }
        let mut held = std::collections::HashMap::<Uuid, usize>::new();
        for job in jobs {
            *held.entry(holder(&db, job).await.unwrap()).or_default() += 1;
        }
        assert_eq!(held.get(&a), Some(&2));
        assert_eq!(held.get(&b), Some(&2));
        assert_eq!(held.get(&c), Some(&2));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_lone_replica_takes_every_job(db: PgPool) {
        let a = replica(&db).await;
        for job in ["j1", "j2", "j3"] {
            assert!(take(&db, job, a).await.unwrap().is_some());
        }
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_draining_replica_releases_its_jobs_and_takes_none(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        take(&db, "j1", a).await.unwrap().unwrap();
        replicas::drain(&db, a).await.unwrap();
        assert_eq!(
            take(&db, "j1", a).await.unwrap(),
            None,
            "draining, it starts nothing new"
        );
        assert_eq!(release(&db, a).await.unwrap(), 1);
        assert_eq!(take(&db, "j1", a).await.unwrap(), None);
        assert!(!current(&db, "j1", a, 1).await.unwrap());
        // A draining replica holding nothing doesn't hold the others back.
        assert_eq!(take(&db, "j1", b).await.unwrap(), Some(2));
        assert_eq!(take(&db, "j2", b).await.unwrap(), Some(1));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_that_never_registered_takes_nothing(db: PgPool) {
        assert_eq!(take(&db, "j1", Uuid::now_v7()).await.unwrap(), None);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_deregistered_replicas_jobs_are_free_at_once(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        take(&db, "j1", a).await.unwrap().unwrap();
        replicas::deregister(&db, a).await.unwrap();
        assert_eq!(take(&db, "j1", b).await.unwrap(), Some(2));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_back_from_a_lapse_takes_its_jobs_anew(db: PgPool) {
        let a = replica(&db).await;
        assert_eq!(take(&db, "room", a).await.unwrap(), Some(1));
        lapse(&db, a).await;
        assert!(!current(&db, "room", a, 1).await.unwrap());
        // Nobody took it meanwhile; still, the run that found it gone doesn't find it valid again.
        assert!(replicas::heartbeat(&db, a).await.unwrap());
        assert!(!current(&db, "room", a, 1).await.unwrap());
        assert_eq!(take(&db, "room", a).await.unwrap(), Some(2));
        // A heartbeat in time keeps them.
        assert!(replicas::heartbeat(&db, a).await.unwrap());
        assert!(current(&db, "room", a, 2).await.unwrap());
        // As does one registered again after it was forgotten.
        replicas::register(&db, a, None).await.unwrap();
        assert!(!current(&db, "room", a, 2).await.unwrap());
        assert_eq!(take(&db, "room", a).await.unwrap(), Some(3));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn replicas_claiming_at_once_share_the_jobs_out(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let jobs = ["j1", "j2", "j3", "j4", "j5", "j6"];
        let mut claims = Vec::new();
        for job in jobs {
            for r in [a, b] {
                let db = db.clone();
                claims.push(tokio::spawn(
                    async move { take(&db, job, r).await.unwrap() },
                ));
            }
        }
        for claim in claims {
            claim.await.unwrap();
        }
        let mut held = std::collections::HashMap::<Uuid, usize>::new();
        for job in jobs {
            if let Some(h) = holder(&db, job).await {
                *held.entry(h).or_default() += 1;
            }
        }
        // Each took its turn: neither got ahead of the other by more than the one it may have taken first.
        let (on_a, on_b) = (
            held.get(&a).copied().unwrap_or(0),
            held.get(&b).copied().unwrap_or(0),
        );
        assert!(on_a.abs_diff(on_b) <= 1, "{held:?}");
        // The rest are taken on a later try.
        for job in jobs {
            for r in [a, b] {
                take(&db, job, r).await.unwrap();
            }
        }
        let mut held = std::collections::HashMap::<Uuid, usize>::new();
        for job in jobs {
            *held.entry(holder(&db, job).await.unwrap()).or_default() += 1;
        }
        assert_eq!((held[&a], held[&b]), (3, 3), "{held:?}");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_lease_is_sure_for_as_long_as_the_heartbeat_has_left(db: PgPool) {
        let a = replica(&db).await;
        take(&db, "gauges", a).await.unwrap().unwrap();
        let ahead = std::time::Duration::from_secs(10);
        assert!(holds_for(&db, "gauges", a, 1, ahead).await.unwrap());
        sqlx::query("update runtime_replicas set heartbeat_at = now() - interval '12 seconds' where id = $1")
            .bind(a)
            .execute(&db)
            .await
            .unwrap();
        assert!(current(&db, "gauges", a, 1).await.unwrap(), "still its own");
        assert!(
            !holds_for(&db, "gauges", a, 1, ahead).await.unwrap(),
            "but another could take it within 10 s"
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_lease_recorded_under_cant_be_taken_until_the_record_is_done(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let lease = Lease::take(&db, a, Job::Listener).await.unwrap();
        let mut recording = db.begin().await.unwrap();
        assert!(lease.fence(&mut recording).await.unwrap());
        // `a` pauses mid-write, past its heartbeat.
        lapse(&db, a).await;
        assert!(
            take(&db, Job::Listener.name(), b).await.is_err(),
            "it gives up waiting"
        );
        recording.commit().await.unwrap();
        assert_eq!(take(&db, Job::Listener.name(), b).await.unwrap(), Some(2));
        let mut late = db.begin().await.unwrap();
        assert!(
            !lease.fence(&mut late).await.unwrap(),
            "a's next record finds it gone"
        );
    }

    /// The quotas kept before the upgrade say which resets are next: each window's, and a limit's end, which for a
    /// limit nobody said the end of is when it's tried again. Those that passed already are kept, not to be announced.
    #[sqlx::test(migrations = false)]
    async fn the_upgrade_keeps_the_resets_the_quotas_say_are_next(db: PgPool) {
        use sqlx::migrate::Migrate;
        const LEASES: i64 = 20261209001500;
        let mut conn = db.acquire().await.unwrap();
        conn.ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in crate::db::MIGRATOR
            .iter()
            .filter(|m| m.version < LEASES && m.migration_type.is_up_migration())
        {
            conn.apply("_sqlx_migrations", migration).await.unwrap();
        }
        drop(conn);
        let windowed = crate::test_util::credential(&db, "dev", "claude").await;
        let limited = crate::test_util::credential(&db, "dev", "chatgpt").await;
        let lapsed = crate::test_util::credential(&db, "dev", "chatgpt-2").await;
        let now = chrono::SubsecRound::trunc_subsecs(chrono::Utc::now(), 0);
        let (next, passed) = (
            now + chrono::Duration::hours(4),
            now - chrono::Duration::hours(1),
        );
        let window = |at: chrono::DateTime<chrono::Utc>| serde_json::json!({"utilization": 0.5, "resets_at": at, "status": "allowed", "observed_at": now});
        let insert = |credential: Uuid, limited: bool, windows: serde_json::Value, observed| {
            sqlx::query(
                "insert into credential_quotas (credential_id, limited, resets_at, windows, observed_at)
                 values ($1, $2, null, $3, $4)",
            )
            .bind(credential)
            .bind(limited)
            .bind(windows)
            .bind(observed)
        };
        let observed = now - chrono::Duration::minutes(10);
        insert(
            windowed,
            false,
            serde_json::json!({"five_hour": window(next), "seven_day": window(passed)}),
            now,
        )
        .execute(&db)
        .await
        .unwrap();
        insert(limited, true, serde_json::json!({}), observed)
            .execute(&db)
            .await
            .unwrap();
        // Tried again half an hour after it was reported, which has passed: the runtime before told of it.
        insert(
            lapsed,
            true,
            serde_json::json!({}),
            now - chrono::Duration::hours(1),
        )
        .execute(&db)
        .await
        .unwrap();
        crate::db::MIGRATOR.run(&db).await.unwrap();

        let resets: Vec<(Uuid, String, chrono::DateTime<chrono::Utc>, bool)> = sqlx::query_as(
            "select credential_id, what, resets_at, announce from quota_resets where announced_at is null
             order by what, resets_at",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        let limit = "limit".to_owned();
        assert_eq!(
            resets,
            [
                (windowed, "five_hour".to_owned(), next, true),
                // Kept, so a report that still says them doesn't make them new, but not announced again.
                (
                    lapsed,
                    limit.clone(),
                    now - chrono::Duration::minutes(30),
                    false
                ),
                (
                    limited,
                    limit,
                    observed + chrono::Duration::minutes(30),
                    true
                ),
                (windowed, "seven_day".to_owned(), passed, false),
            ]
        );
    }
}
