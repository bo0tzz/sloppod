//! Claims on the rows background loops act on (ADR 38, class 2), kept in `row_claims` for the loops whose rows have
//! no claim columns of their own: every replica runs the loop, and acts only on the rows it claimed. A claim lapses
//! with its replica's heartbeat, so a dead replica's rows are taken by another, and is deleted when its loop is done
//! with the row. Its number is checked where an outcome is recorded that a stale worker could set back ([`holds`]).

use std::collections::HashMap;

use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use uuid::Uuid;

use crate::replicas::{DEAD_AFTER, lapsed};

/// The loops that claim rows here, each its own `kind`, so one row is claimed by each separately.
pub mod kinds {
    /// Purging a session: deleted (`lifecycle::purge_deleted`), or stopped and its volume not kept
    /// (`storage::purge_stopped`); by session.
    pub const PURGE: &str = "purge";
    /// Archiving a parked session (`lifecycle::archive_parked`), by session.
    pub const ARCHIVE: &str = "archive";
    /// Choosing and waking the next session to check for archiving, of which one runs at a time: one key.
    pub const ARCHIVE_CHECK: &str = "archive_check";
    /// Releasing a parked or stopped session's pod-side objects (`storage::release_unused`), by session.
    pub const RELEASE: &str = "release";
    /// Giving up on a copied workspace and placing its session fresh (`lifecycle::sweep_copied_workspaces`), by
    /// session.
    pub const COPIED_WORKSPACE: &str = "copied_workspace";
}

/// Claims for `replica` those of `keys` that no live replica holds under `kind`, and gives back each one it got with
/// its claim's number. A replica takes its own claim again, numbered anew: a loop's passes on one replica run one at
/// a time, so one it holds is left from a pass that couldn't let it go.
pub async fn take(
    db: &PgPool,
    kind: &str,
    keys: &[String],
    replica: Uuid,
) -> sqlx::Result<HashMap<String, i64>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "insert into row_claims (kind, key, claimed_by) select $1, key, $2 from unnest($3::text[]) key \
         on conflict (kind, key) do update set claimed_by = excluded.claimed_by, \
           claim = nextval('row_claim_numbers'), claimed_at = now() \
         where row_claims.claimed_by = excluded.claimed_by or {} \
         returning key, claim",
        lapsed("row_claims.claimed_by", "$4")
    )))
    .bind(kind)
    .bind(replica)
    .bind(keys)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Lets go of a claim, once its loop is done with the row; says whether it was still the row's claim.
pub async fn release(db: &PgPool, kind: &str, key: &str, claim: i64) -> sqlx::Result<bool> {
    let deleted = sqlx::query("delete from row_claims where kind = $1 and key = $2 and claim = $3")
        .bind(kind)
        .bind(key)
        .bind(claim)
        .execute(db)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// Whether `claim` is still the row's claim, holding it so in `conn`'s transaction: an outcome written in the same
/// transaction is written only under the current claim, and no newer claim is taken before it commits.
pub async fn holds(
    conn: &mut PgConnection,
    kind: &str,
    key: &str,
    claim: i64,
) -> sqlx::Result<bool> {
    let held: Option<i64> = sqlx::query_scalar(
        "select claim from row_claims where kind = $1 and key = $2 and claim = $3 for update",
    )
    .bind(kind)
    .bind(key)
    .bind(claim)
    .fetch_optional(conn)
    .await?;
    Ok(held.is_some())
}

/// Deletes the claims of replicas that are dead or gone, whose rows no loop listed again to take them over; says how
/// many. Numbers are never given out twice, so a stale worker's number doesn't match a claim made after this.
pub async fn forget_lapsed(db: &PgPool) -> sqlx::Result<u64> {
    let deleted = sqlx::query(AssertSqlSafe(format!(
        "delete from row_claims where {}",
        lapsed("claimed_by", "$1")
    )))
    .bind(DEAD_AFTER.as_secs_f64())
    .execute(db)
    .await?;
    Ok(deleted.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replicas;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        replicas::register(db, id, None).await.unwrap();
        id
    }

    async fn lapse(db: &PgPool, replica: Uuid) {
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
        )
        .bind(replica)
        .execute(db)
        .await
        .unwrap();
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| (*k).to_owned()).collect()
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_is_held_by_one_live_replica_at_a_time(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let got = take(&db, "k", &keys(&["one", "two"]), a).await.unwrap();
        assert_eq!(got.len(), 2);
        let other = take(&db, "k", &keys(&["one", "two", "three"]), b)
            .await
            .unwrap();
        assert_eq!(
            other.keys().collect::<Vec<_>>(),
            ["three"],
            "not those a live replica holds"
        );
        assert_eq!(
            take(&db, "other", &keys(&["one"]), b).await.unwrap().len(),
            1,
            "each loop claims a row of its own"
        );

        // Released, it's free; a stale number lets nothing go.
        assert!(!release(&db, "k", "one", got["one"] + 100).await.unwrap());
        assert!(release(&db, "k", "one", got["one"]).await.unwrap());
        assert!(!release(&db, "k", "one", got["one"]).await.unwrap());
        let one = take(&db, "k", &keys(&["one"]), b).await.unwrap();
        assert!(one["one"] > got["one"], "numbered anew, never as before");

        // A dead replica's claim is taken over, and its worker's number no longer holds the row.
        lapse(&db, a).await;
        let two = take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert!(two["two"] > got["two"]);
        let mut tx = db.begin().await.unwrap();
        assert!(!holds(&mut tx, "k", "two", got["two"]).await.unwrap());
        assert!(holds(&mut tx, "k", "two", two["two"]).await.unwrap());
        tx.commit().await.unwrap();

        // A replica takes its own claim again, after a pass that couldn't let it go.
        let again = take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert!(again["two"] > two["two"]);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_taking_at_once_split_the_rows(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let all: Vec<String> = (0..50).map(|i| i.to_string()).collect();
        let (x, y) = tokio::join!(take(&db, "k", &all, a), take(&db, "k", &all, b));
        let (x, y) = (x.unwrap(), y.unwrap());
        assert_eq!(x.len() + y.len(), all.len());
        assert!(x.keys().all(|k| !y.contains_key(k)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_dead_replicas_claims_are_forgotten(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        take(&db, "k", &keys(&["one"]), a).await.unwrap();
        take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert_eq!(forget_lapsed(&db).await.unwrap(), 0);
        replicas::deregister(&db, a).await.unwrap();
        assert_eq!(forget_lapsed(&db).await.unwrap(), 1);
    }
}
