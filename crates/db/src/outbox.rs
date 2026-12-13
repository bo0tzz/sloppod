//! What a watch is about to tell its session, kept until the session's queue has it (ADR 38, "Effects inside
//! sloppod"). A watch that acts on GitHub and then tells its session writes what it will tell here first, under its
//! claim; it's cleared in the transaction that records the watch's outcome, once the notice was queued. A worker that
//! died or failed to queue between the two leaves it for the one that takes the watch over, which tells it before
//! deciding anything new: GitHub, already changed, would otherwise give it nothing to tell.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::claims;

/// Keeps `pending` as what the watch of `kind` and `key` is about to tell session `session`, replacing what it kept
/// before, if `claim` is still the watch's claim; says whether it was kept. Nothing is to be done on GitHub unless it
/// was: a worker whose claim lapsed leaves that to the one that took it.
pub async fn put(
    db: &PgPool,
    kind: &str,
    key: &str,
    claim: i64,
    session: Uuid,
    pending: &Value,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    if !claims::holds(&mut tx, kind, key, claim).await? {
        return Ok(false);
    }
    sqlx::query(
        "insert into watch_outbox (kind, key, session_id, pending) values ($1, $2, $3, $4) \
         on conflict (kind, key) do update set session_id = excluded.session_id, pending = excluded.pending, \
           created_at = now()",
    )
    .bind(kind)
    .bind(key)
    .bind(session)
    .bind(pending)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// What the watch of `kind` and `key` was about to tell and hasn't yet, if anything, with the session it was for:
/// told to that one, whichever session the watch is for now.
pub async fn pending(db: &PgPool, kind: &str, key: &str) -> sqlx::Result<Option<(Uuid, Value)>> {
    sqlx::query_as("select session_id, pending from watch_outbox where kind = $1 and key = $2")
        .bind(kind)
        .bind(key)
        .fetch_optional(db)
        .await
}

/// Forgets what the watch of `kind` and `key` was about to tell: told, or no longer true. In the transaction that
/// records the watch's outcome under its claim.
pub async fn clear(conn: &mut PgConnection, kind: &str, key: &str) -> sqlx::Result<()> {
    sqlx::query("delete from watch_outbox where kind = $1 and key = $2")
        .bind(kind)
        .bind(key)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Forgets what the watch was about to tell, under its claim, when that was never made true (its action didn't take);
/// says whether it was still the watch's claim.
pub async fn drop_pending(db: &PgPool, kind: &str, key: &str, claim: i64) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    if !claims::holds(&mut tx, kind, key, claim).await? {
        return Ok(false);
    }
    clear(&mut tx, kind, key).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        crate::replicas::register(db, id, None).await.unwrap();
        id
    }

    /// Kept only under the watch's current claim, readable by whoever takes it over, and replaced rather than added to.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_pending_notice_is_kept_under_the_claim_for_whoever_takes_the_watch_over(db: PgPool) {
        let session = crate::test_util::session(&db, "dev").await;
        let (kind, key) = (claims::kinds::STACK_WATCH, "w".to_owned());
        let (old, new) = (replica(&db).await, replica(&db).await);
        let stale = claims::take(&db, kind, std::slice::from_ref(&key), old)
            .await
            .unwrap()[&key];
        assert!(
            put(&db, kind, &key, stale, session, &json!({"moved": 1}))
                .await
                .unwrap()
        );
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
        )
        .bind(old)
        .execute(&db)
        .await
        .unwrap();
        let current = claims::take(&db, kind, std::slice::from_ref(&key), new)
            .await
            .unwrap()[&key];
        assert_eq!(
            pending(&db, kind, &key).await.unwrap(),
            Some((session, json!({"moved": 1})))
        );

        assert!(
            !put(&db, kind, &key, stale, session, &json!({"moved": 2}))
                .await
                .unwrap(),
            "not under a lapsed claim"
        );
        assert!(!drop_pending(&db, kind, &key, stale).await.unwrap());
        assert!(
            put(&db, kind, &key, current, session, &json!({"moved": 3}))
                .await
                .unwrap()
        );
        assert_eq!(
            pending(&db, kind, &key).await.unwrap(),
            Some((session, json!({"moved": 3})))
        );
        assert_eq!(
            pending(&db, claims::kinds::LANDING_WATCH, &key)
                .await
                .unwrap(),
            None
        );

        assert!(drop_pending(&db, kind, &key, current).await.unwrap());
        assert_eq!(pending(&db, kind, &key).await.unwrap(), None);
    }
}
