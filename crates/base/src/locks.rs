//! Locks that hold across the runtime's replicas (ADR 38): a Postgres advisory lock per key, held on a connection of
//! its own for as long as it's held. A paused process keeps its connection, so it keeps the lock; one that died, or
//! dropped the lock, closes the connection, which lets it go.
//!
//! The connection is opened for the lock rather than taken from the pool, so however many keys are waited on at once,
//! the pool is left for the work done under them. Each replica first takes a process-local lock on the same key, so it
//! waits on a key with at most one connection.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use sqlx::{ConnectOptions, PgConnection, PgPool};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The runtime's locks: one per process.
pub static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);

/// The locks of one process. Tests make one per replica they play.
#[derive(Default)]
pub struct Locks {
    local: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// A lock that's held until it's dropped, which closes its connection.
pub struct Held {
    _conn: PgConnection,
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
        let mut conn = db.connect_options().connect().await?;
        sqlx::query("select pg_advisory_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut conn)
            .await?;
        Ok(Held {
            _conn: conn,
            _local: local,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;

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

    /// More keys held at once than the pool has connections still leave it to the work done under them.
    #[sqlx::test]
    async fn locks_on_many_keys_leave_the_pool_to_the_work(db: PgPool) {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        let locks = Arc::new(Locks::default());
        let held = futures::future::join_all((0..8).map(|i| {
            let (locks, pool) = (locks.clone(), pool.clone());
            async move {
                let held = locks.lock(&pool, &format!("key {i}")).await.unwrap();
                sqlx::query("select 1").execute(&pool).await.unwrap();
                held
            }
        }));
        let held = tokio::time::timeout(Duration::from_secs(10), held)
            .await
            .expect("every holder got on with its work");
        assert_eq!(held.len(), 8);
    }
}
