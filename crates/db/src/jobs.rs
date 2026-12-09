//! Leases of the jobs that must run once in total across the runtime's replicas (ADR 38, class 3). A lease is held by
//! a replica while that replica is alive; a claim adds one to its epoch, which a run checks where it records what it
//! did, so a run that paused past its lease records nothing.

use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::replicas::{self, DEAD_AFTER};

/// The epoch of the lease on `job` that `replica` holds: its own, or a free one it claims now. A lease is free when it
/// was never taken, was released, or its replica is dead. The replica takes a free one only while it's alive, not
/// draining, and holds no more leases than any other live replica that isn't draining, so the jobs are shared out.
pub async fn take(db: &PgPool, job: &str, replica: Uuid) -> sqlx::Result<Option<i64>> {
    let held: Option<i64> =
        sqlx::query_scalar("select epoch from job_leases where name = $1 and replica_id = $2")
            .bind(job)
            .bind(replica)
            .fetch_optional(db)
            .await?;
    if held.is_some() {
        return Ok(held);
    }
    let live = "not r.draining and r.heartbeat_at > now() - make_interval(secs => $3)";
    sqlx::query_scalar(AssertSqlSafe(format!(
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
    .fetch_optional(db)
    .await
}

/// Whether `replica` still holds the lease on `job` it took at `epoch`: nobody claimed it since, and it wasn't released.
pub async fn current(db: &PgPool, job: &str, replica: Uuid, epoch: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from job_leases where name = $1 and replica_id = $2 and epoch = $3)",
    )
    .bind(job)
    .bind(replica)
    .bind(epoch)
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
        assert_eq!(take(&db, "room", a).await.unwrap(), Some(1), "its own, kept");
        assert_eq!(take(&db, "room", b).await.unwrap(), None);
        assert!(current(&db, "room", a, 1).await.unwrap());

        lapse(&db, a).await;
        assert_eq!(take(&db, "room", b).await.unwrap(), Some(2));
        assert!(!current(&db, "room", a, 1).await.unwrap(), "a's run is fenced");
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
}
