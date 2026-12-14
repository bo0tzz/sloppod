//! Carrying an approved proposal out once, however many replicas try (ADR 38, "Proposals"). A replica takes a
//! proposal's advisory lock on a connection it holds for as long as it carries the proposal out, then claims the row;
//! its outcome is recorded only under that claim. A paused replica keeps its connection, so it keeps the lock, and
//! nobody else claims the row meanwhile however old its claim gets.

use serde_json::Value;
use sloppod_protocol::api::ProposalStatus;
use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, FromRow, PgPool, Postgres};
use uuid::Uuid;

use crate::db::{PROPOSAL_COLUMNS, ProposalRow};
use crate::replicas::DEAD_AFTER;

/// The advisory lock of proposal `$1`.
const LOCK: &str = "hashtextextended('sloppod.proposal:' || $1::text, 0)";

/// A claim on a proposal that lapsed: the replica that took it is dead, or gone.
const LAPSED: &str = "(claimed_by is null or not exists (select 1 from runtime_replicas r \
                      where r.id = claimed_by and r.heartbeat_at > now() - make_interval(secs => {DEAD})))";

fn unclaimed(dead_param: &str) -> String {
    LAPSED.replace("{DEAD}", dead_param)
}

/// An approved proposal this replica holds, to carry out: its lock, held until [`Execution::release`] (or the drop),
/// and its claim.
pub struct Execution {
    conn: Option<PoolConnection<Postgres>>,
    pub proposal: ProposalRow,
    /// The claim's number, which its outcome is recorded under.
    pub claim: i64,
    /// An earlier claim was taken and not finished: what that attempt did is unknown. It may have acted, or its
    /// requests may still land, so a create GitHub would repeat isn't tried again.
    pub uncertain: bool,
    _working: crate::claims::Working,
}

#[derive(FromRow)]
struct Claimed {
    #[sqlx(flatten)]
    proposal: ProposalRow,
    claim: i64,
    uncertain: bool,
}

/// Approved proposals nobody is carrying out: never claimed, or claimed by a replica that died since.
pub async fn claimable(db: &PgPool) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where status = 'approved' and {} order by decided_at",
        unclaimed("$1")
    )))
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await
    .map(crate::db::readable_rows)
}

/// Takes approved proposal `id` for `replica` to carry out; `None` if it isn't to be: another replica holds its lock or
/// a live claim on it, or it isn't approved any more.
pub async fn take(db: &PgPool, id: Uuid, replica: Uuid) -> sqlx::Result<Option<Execution>> {
    // A replica that drains carries nothing more out, and waits for what it's carrying out (ADR 38).
    let Some(working) = crate::claims::working(replica) else {
        return Ok(None);
    };
    let mut conn = db.acquire().await?;
    let locked: bool = sqlx::query_scalar(AssertSqlSafe(format!(
        "select pg_try_advisory_lock({LOCK})"
    )))
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if !locked {
        return Ok(None);
    }
    let mut held = Held(Some(conn));
    let claimed: Option<Claimed> = sqlx::query_as(AssertSqlSafe(format!(
        "with earlier as (select id as earlier_id, claimed_by as earlier_by from proposals where id = $1 for update) \
         update proposals set claimed_by = $2, claim = claim + 1, progress = null from earlier \
         where id = earlier_id and status = 'approved' and {} \
         returning {PROPOSAL_COLUMNS}, claim, earlier_by is not null as uncertain",
        unclaimed("$3")
    )))
    .bind(id)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(&mut **held.0.as_mut().unwrap())
    .await?;
    let Some(claimed) = claimed else {
        unlock(held.0.take().unwrap(), id).await;
        return Ok(None);
    };
    Ok(Some(Execution {
        conn: held.0.take(),
        _working: working,
        proposal: claimed.proposal,
        claim: claimed.claim,
        uncertain: claimed.uncertain,
    }))
}

/// Records what carrying out proposal `id` came to, if `claim` is still its claim and it's still approved; `None` if
/// not, when a newer claim's worker records it instead.
pub async fn finish(
    db: &PgPool,
    id: Uuid,
    claim: i64,
    status: ProposalStatus,
    result: Option<&Value>,
    error: Option<&str>,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = $3, result = $4, error = $5, progress = null \
         where id = $1 and claim = $2 and status = 'approved' returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(claim)
    .bind(status.as_str())
    .bind(result)
    .bind(error)
    .fetch_optional(db)
    .await
}

/// Records what carrying out proposal `id` under `claim` waits on now (`None`: nothing); `None` if that isn't its claim
/// any more, or it isn't approved.
pub async fn progress(
    db: &PgPool,
    id: Uuid,
    claim: i64,
    progress: Option<&Value>,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set progress = $3 where id = $1 and claim = $2 and status = 'approved' \
         returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(claim)
    .bind(progress)
    .fetch_optional(db)
    .await
}

impl Execution {
    /// Lets the proposal's lock go, once its outcome is recorded.
    pub async fn release(mut self) {
        if let Some(conn) = self.conn.take() {
            unlock(conn, self.proposal.id).await;
        }
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        Held(self.conn.take());
    }
}

/// A connection holding a proposal's lock. Dropped without being unlocked (an error, a panic), it's closed rather than
/// given back to the pool, which would keep the lock for whoever takes the connection next.
struct Held(Option<PoolConnection<Postgres>>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            drop(conn.detach());
        }
    }
}

/// Unlocks proposal `id`'s lock and gives the connection back; one that can't is closed, which lets the lock go too.
async fn unlock(mut conn: PoolConnection<Postgres>, id: Uuid) {
    let unlocked =
        sqlx::query_scalar::<_, bool>(AssertSqlSafe(format!("select pg_advisory_unlock({LOCK})")))
            .bind(id)
            .fetch_one(&mut *conn)
            .await;
    if !matches!(unlocked, Ok(true)) {
        drop(conn.detach());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, replicas, test_util};

    async fn approved(db: &PgPool) -> Uuid {
        let session = test_util::session(db, "dev").await;
        let row = db::insert_proposal(
            db,
            session,
            "github.issues.create",
            ProposalStatus::Pending,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        db::decide_proposal(
            db,
            row.id,
            ProposalStatus::Approved,
            &row.payload,
            None,
            "dev",
        )
        .await
        .unwrap()
        .unwrap();
        row.id
    }

    async fn lapse(db: &PgPool, replica: Uuid) {
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1",
        )
        .bind(replica)
        .execute(db)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_proposal_is_held_by_one_replica_until_its_claim_lapses_and_its_lock_goes(
        db: PgPool,
    ) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, a, None).await.unwrap();
        replicas::register(&db, b, None).await.unwrap();
        let id = approved(&db).await;
        assert_eq!(claimable(&db).await.unwrap().len(), 1);

        let first = take(&db, id, a).await.unwrap().unwrap();
        assert_eq!((first.claim, first.uncertain), (1, false));
        assert!(
            take(&db, id, b).await.unwrap().is_none(),
            "its lock is held"
        );
        assert!(
            claimable(&db).await.unwrap().is_empty(),
            "its claim is live"
        );

        // Paused past its claim: the claim lapses, but the lock it holds keeps the proposal its.
        lapse(&db, a).await;
        assert_eq!(claimable(&db).await.unwrap().len(), 1);
        assert!(
            take(&db, id, b).await.unwrap().is_none(),
            "its lock is held"
        );

        // Gone: its connection closes and the lock with it. The next claim doesn't know what the first did.
        drop(first);
        let second = until_taken(&db, id, b).await;
        assert_eq!((second.claim, second.uncertain), (2, true));
        assert!(
            finish(&db, id, 1, ProposalStatus::Executed, None, None)
                .await
                .unwrap()
                .is_none(),
            "the stale claim records nothing"
        );
        let done = finish(&db, id, 2, ProposalStatus::Failed, None, Some("no"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, ProposalStatus::Failed);
        second.release().await;
        assert!(take(&db, id, a).await.unwrap().is_none(), "it's finished");
        assert!(claimable(&db).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_released_lock_is_free_while_a_live_claim_keeps_others_off(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, a, None).await.unwrap();
        replicas::register(&db, b, None).await.unwrap();
        let id = approved(&db).await;
        take(&db, id, a).await.unwrap().unwrap().release().await;
        // Its live claim keeps it from b, though the lock is free.
        assert!(take(&db, id, b).await.unwrap().is_none());
        lapse(&db, a).await;
        let again = take(&db, id, b).await.unwrap().unwrap();
        assert_eq!((again.claim, again.uncertain), (2, true));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn progress_is_recorded_under_its_claim_and_goes_with_it(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, a, None).await.unwrap();
        replicas::register(&db, b, None).await.unwrap();
        let id = approved(&db).await;
        let waiting = serde_json::json!({"note": "waiting", "until": "2026-12-14T16:10:00Z"});
        let first = take(&db, id, a).await.unwrap().unwrap();
        let row = progress(&db, id, 1, Some(&waiting)).await.unwrap().unwrap();
        let shown = row.to_api().progress.unwrap();
        assert_eq!(
            (shown.note.as_str(), shown.until.as_deref()),
            ("waiting", Some("2026-12-14T16:10:00Z"))
        );

        // A later claim doesn't inherit what the earlier attempt waited on, and the earlier one can't set it again.
        first.release().await;
        lapse(&db, a).await;
        let second = take(&db, id, b).await.unwrap().unwrap();
        assert!(second.proposal.progress.is_none());
        assert!(
            progress(&db, id, 1, Some(&waiting))
                .await
                .unwrap()
                .is_none()
        );

        progress(&db, id, 2, Some(&waiting)).await.unwrap().unwrap();
        let done = finish(&db, id, 2, ProposalStatus::Executed, None, None)
            .await
            .unwrap()
            .unwrap();
        assert!(done.progress.is_none(), "it's gone once carried out");
    }

    /// Takes the proposal once the lock a closed connection held has gone, which Postgres sees shortly after.
    async fn until_taken(db: &PgPool, id: Uuid, replica: Uuid) -> Execution {
        for _ in 0..100 {
            if let Some(execution) = take(db, id, replica).await.unwrap() {
                return execution;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the lock never went");
    }

    /// A proposal the runtime before claims was carrying out when it stopped: the migration leaves it uncertain, so
    /// what it may have posted isn't posted again.
    #[sqlx::test(migrations = false)]
    async fn a_proposal_approved_before_claims_is_uncertain_after_the_upgrade(db: PgPool) {
        use sqlx::migrate::Migrate;
        const CLAIMS: i64 = 20261208230000;
        let mut conn = db.acquire().await.unwrap();
        conn.ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in db::MIGRATOR
            .iter()
            .filter(|m| m.version < CLAIMS && m.migration_type.is_up_migration())
        {
            conn.apply("_sqlx_migrations", migration).await.unwrap();
        }
        drop(conn);
        // Inserted by hand: the schema is as it was then, so the session columns read back today may not be there yet.
        let session = Uuid::now_v7();
        sqlx::query("insert into sessions (id, owner, title, agent) values ($1, 'dev', 'test', 'claude-code')")
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into proposals (id, session_id, kind, status, payload) values ($1, $2, 'k', 'approved', '{}')",
        )
        .bind(id)
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
        db::MIGRATOR.run(&db).await.unwrap();

        let replica = Uuid::now_v7();
        replicas::register(&db, replica, None).await.unwrap();
        assert_eq!(claimable(&db).await.unwrap().len(), 1);
        let execution = take(&db, id, replica).await.unwrap().unwrap();
        assert_eq!((execution.claim, execution.uncertain), (2, true));
    }
}
