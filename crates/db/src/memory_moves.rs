//! Session pods moving to a node with room for the memory they need (ADR 39): asked for by the agent when its node
//! couldn't fit the growth in place, carried out by whichever replica owns the session at the session's first quiet
//! moment.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Move {
    pub session_id: Uuid,
    /// The memory, in bytes, the new pod is placed with.
    pub size: i64,
    /// What the pod had when the move was asked for.
    pub from_size: i64,
    pub asked_at: DateTime<Utc>,
    /// When the pod was replaced at `size`; none until the session was quiet for it.
    pub moved_at: Option<DateTime<Utc>>,
}

/// Records that the session's pod is to move for `size` bytes, from `from`. One already asked and not yet carried
/// out keeps the larger size; one under way is left as it is. Says whether one was under way.
pub async fn want(db: &PgPool, session: Uuid, size: u64, from: u64) -> sqlx::Result<bool> {
    let under_way: Option<bool> = sqlx::query_scalar(
        "insert into memory_moves (session_id, size, from_size) values ($1, $2, $3) \
         on conflict (session_id) do update set size = greatest(memory_moves.size, excluded.size) \
         where memory_moves.moved_at is null \
         returning false",
    )
    .bind(session)
    .bind(size as i64)
    .bind(from as i64)
    .fetch_optional(db)
    .await?;
    Ok(under_way.is_none())
}

pub async fn get(db: &PgPool, session: Uuid) -> sqlx::Result<Option<Move>> {
    sqlx::query_as("select * from memory_moves where session_id = $1")
        .bind(session)
        .fetch_optional(db)
        .await
}

/// Every move asked for and not yet over.
pub async fn all(db: &PgPool) -> sqlx::Result<Vec<Move>> {
    sqlx::query_as("select * from memory_moves order by asked_at")
        .fetch_all(db)
        .await
}

/// Records that the session's pod was replaced for its move.
pub async fn moved(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("update memory_moves set moved_at = now() where session_id = $1")
        .bind(session)
        .execute(db)
        .await
        .map(|_| ())
}

/// The move is over: done, given up, or moot.
pub async fn forget(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from memory_moves where session_id = $1")
        .bind(session)
        .execute(db)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_move_keeps_the_larger_size_until_it_is_under_way(db: PgPool) {
        let session = crate::test_util::session(&db, "dev").await;
        assert!(!want(&db, session, 3 << 30, 1 << 30).await.unwrap());
        assert!(!want(&db, session, 2 << 30, 1 << 30).await.unwrap());
        assert_eq!(get(&db, session).await.unwrap().unwrap().size, 3 << 30);
        assert!(!want(&db, session, 4 << 30, 1 << 30).await.unwrap());
        moved(&db, session).await.unwrap();
        assert!(want(&db, session, 5 << 30, 1 << 30).await.unwrap());
        let row = get(&db, session).await.unwrap().unwrap();
        assert_eq!(row.size, 4 << 30);
        assert!(row.moved_at.is_some());
        assert_eq!(all(&db).await.unwrap().len(), 1);
        forget(&db, session).await.unwrap();
        assert!(get(&db, session).await.unwrap().is_none());
    }
}
