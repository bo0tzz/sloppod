//! Locks that hold across the runtime's replicas (ADR 38): a Postgres advisory lock per key, taken in a transaction
//! that's kept open while it's held. A paused process keeps its transaction, so it keeps the lock; one that died loses
//! its connection, and the lock with it.
//!
//! Each replica first takes a process-local lock on the same key, so it waits on a key with at most one of its
//! connections: waiters don't use up the pool that the holder needs to get on.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The runtime's locks: one per process.
pub static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);

/// The locks of one process. Tests make one per replica they play.
#[derive(Default)]
pub struct Locks {
    local: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// A lock that's held until it's dropped.
pub struct Held {
    _tx: Transaction<'static, Postgres>,
    _local: OwnedMutexGuard<()>,
}

impl Locks {
    /// Waits for `key`'s lock, across replicas, and holds it.
    pub async fn lock(&self, db: &PgPool, key: &str) -> sqlx::Result<Held> {
        let local = {
            let mut held = self.local.lock().unwrap();
            // Keys nobody holds or waits on aren't kept.
            held.retain(|_, lock| Arc::strong_count(lock) > 1);
            held.entry(key.to_owned()).or_default().clone()
        };
        let local = local.lock_owned().await;
        let mut tx = db.begin().await?;
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        Ok(Held {
            _tx: tx,
            _local: local,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[sqlx::test]
    async fn a_key_is_held_by_one_replica_at_a_time(db: PgPool) {
        let (a, b) = (Locks::default(), Locks::default());
        let held = a.lock(&db, "k").await.unwrap();
        let other = b.lock(&db, "other").await.unwrap();
        let waiting = tokio::spawn({
            let db = db.clone();
            async move { b.lock(&db, "k").await.map(drop) }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "another replica waits for the key");
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("it gets the key once it's let go")
            .unwrap()
            .unwrap();
        drop(other);
    }
}
