//! The runtime's replicas (ADR 38): each process's row, its heartbeat, and who is alive.

use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// How often a replica writes its heartbeat.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);

/// How old a replica's heartbeat may be before it counts as dead, and what it held is free to take.
pub const DEAD_AFTER: Duration = Duration::from_secs(20);

/// How long a replica goes without writing its heartbeat before it stops acting as any session's owner by itself:
/// sooner than the others may take it for dead ([`DEAD_AFTER`]).
pub const STEP_DOWN_AFTER: Duration = Duration::from_secs(15);

/// How long a dead replica's row is kept, for seeing what ran when, before it's deleted. A clean shutdown deletes its
/// own at once; this is for those that didn't get to.
pub const FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);

/// SQL that says whether the claim whose replica is in `column` lapsed (ADR 38): it was never taken, or the replica that
/// took it is dead or gone. `dead` is the parameter bound to [`DEAD_AFTER`] in seconds.
pub fn lapsed(column: &str, dead: &str) -> String {
    format!(
        "({column} is null or not exists (select 1 from runtime_replicas r \
         where r.id = {column} and r.heartbeat_at > now() - make_interval(secs => {dead})))"
    )
}

#[derive(Debug, Clone, FromRow)]
pub struct ReplicaRow {
    pub id: Uuid,
    pub address: Option<String>,
    pub started_at: DateTime<Utc>,
    pub heartbeat_at: DateTime<Utc>,
    pub draining: bool,
}

/// Registers a replica that has just started; a row it had (written again after it was taken for dead) is replaced.
/// One registered again comes back holding no job or session leases (`jobs`, `owners`): it takes them anew, at a new
/// epoch. It isn't a target for others' hand-offs until it can accept links ([`accept_links`]).
pub async fn register(db: &PgPool, id: Uuid, address: Option<IpAddr>) -> sqlx::Result<()> {
    register_as(db, id, address, false).await
}

/// [`register`], marking the row draining from the start if `draining`: a replica whose row went while it was down,
/// and that writes it again as it drains, isn't taken for one that takes sessions on (ADR 38).
pub async fn register_as(
    db: &PgPool,
    id: Uuid,
    address: Option<IpAddr>,
    draining: bool,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "insert into runtime_replicas (id, address, draining, accepts_links) values ($1, $2, $3, false)
         on conflict (id) do update set address = excluded.address, heartbeat_at = now(),
             draining = runtime_replicas.draining or excluded.draining, accepts_links = false",
    )
    .bind(id)
    .bind(address.map(|a| a.to_string()))
    .bind(draining)
    .execute(&mut *tx)
    .await?;
    sqlx::query("update job_leases set replica_id = null where replica_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update session_owners set replica_id = null where replica_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Writes the replica's heartbeat; says whether its row was there to write it to (it's gone once it was forgotten).
/// A replica whose heartbeat had lapsed was dead to the others meanwhile, so it comes back holding no job leases: a run
/// of its that checked its lease while it was dead mustn't find it valid again at the same epoch. Nor does it hold
/// its session leases: a session another replica could have claimed meanwhile is claimed again, at a new epoch.
pub async fn heartbeat(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let written: i64 = sqlx::query_scalar(
        "with was as (select heartbeat_at from runtime_replicas where id = $1),
         renewed as (update runtime_replicas set heartbeat_at = now() where id = $1 returning id),
         dropped as (
             update job_leases set replica_id = null where replica_id = $1
                 and exists (select 1 from was where heartbeat_at <= now() - make_interval(secs => $2))
         ),
         unowned as (
             update session_owners set replica_id = null where replica_id = $1
                 and exists (select 1 from was where heartbeat_at <= now() - make_interval(secs => $2))
         )
         select count(*) from renewed",
    )
    .bind(id)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_one(db)
    .await?;
    Ok(written > 0)
}

/// Marks the replica as able to take sessions handed to it (ADR 38, "Deploys"): it has bound the listener supervisors
/// link to. Only while it isn't draining: the row is locked by this and by [`drain`] in turn, so a replica marked
/// draining stays no target, whichever comes first. Says whether it was marked.
pub async fn accept_links(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let marked = sqlx::query(
        "update runtime_replicas set accepts_links = true where id = $1 and not draining",
    )
    .bind(id)
    .execute(db)
    .await?
    .rows_affected();
    Ok(marked > 0)
}

/// Marks the replica as taking no sessions handed to it, as it starts to stop (ADR 38, "Deploys").
pub async fn refuse_links(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update runtime_replicas set accepts_links = false where id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Marks the replica as draining, as it starts to stop: it takes nothing new on, and others needn't send it any.
/// Says whether its row was there to mark.
pub async fn drain(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let marked = sqlx::query("update runtime_replicas set draining = true where id = $1")
        .bind(id)
        .execute(db)
        .await?
        .rows_affected();
    Ok(marked > 0)
}

/// Deletes the replica's row, as it stops: what it held is free at once rather than when its heartbeat ages.
pub async fn deregister(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from runtime_replicas where id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The replicas whose heartbeat is recent enough that they count as alive.
pub async fn alive(db: &PgPool) -> sqlx::Result<Vec<ReplicaRow>> {
    sqlx::query_as(
        "select * from runtime_replicas where heartbeat_at > now() - make_interval(secs => $1)
         order by started_at",
    )
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await
}

/// Deletes the rows of replicas dead for longer than [`FORGET_AFTER`]; says how many.
pub async fn forget_dead(db: &PgPool) -> sqlx::Result<u64> {
    let deleted = sqlx::query(
        "delete from runtime_replicas where heartbeat_at < now() - make_interval(secs => $1)",
    )
    .bind(FORGET_AFTER.as_secs_f64())
    .execute(db)
    .await?;
    Ok(deleted.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_is_alive_while_its_heartbeat_is_recent(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        register(&db, a, Some("10.0.0.1".parse().unwrap()))
            .await
            .unwrap();
        register(&db, b, None).await.unwrap();
        let ids = |rows: Vec<ReplicaRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(alive(&db).await.unwrap()), [a, b]);

        sqlx::query("update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1")
            .bind(b)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(ids(alive(&db).await.unwrap()), [a]);
        assert!(heartbeat(&db, b).await.unwrap());
        assert_eq!(ids(alive(&db).await.unwrap()), [a, b]);

        drain(&db, a).await.unwrap();
        let rows = alive(&db).await.unwrap();
        assert!(
            rows.iter().find(|r| r.id == a).unwrap().draining,
            "a draining replica is still alive"
        );
        assert!(!rows.iter().find(|r| r.id == b).unwrap().draining);

        deregister(&db, a).await.unwrap();
        assert!(!heartbeat(&db, a).await.unwrap(), "its row is gone");
        assert_eq!(ids(alive(&db).await.unwrap()), [b]);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_long_dead_replica_is_forgotten(db: PgPool) {
        let (dead, alive_) = (Uuid::now_v7(), Uuid::now_v7());
        register(&db, dead, None).await.unwrap();
        register(&db, alive_, None).await.unwrap();
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '25 hours' where id = $1",
        )
        .bind(dead)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(forget_dead(&db).await.unwrap(), 1);
        assert_eq!(forget_dead(&db).await.unwrap(), 0);
        assert!(heartbeat(&db, alive_).await.unwrap());
    }
}
