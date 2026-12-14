//! Locks that hold across the runtime's replicas (ADR 38): a Postgres advisory lock per key, held on a connection of
//! its own for as long as it's held. A paused process keeps its connection, so it keeps the lock; one that died, or
//! dropped the lock, closes the connection, which lets it go.
//!
//! The connection is opened for the lock rather than taken from the pool, so however many keys are waited on at once,
//! the pool is left for the work done under them. A replica opens at most [`CONNECTIONS`] of them at once, so they leave
//! Postgres room for everything else, and it first takes a process-local lock on the same key, so it waits on a key
//! with at most one.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};

use sqlx::{ConnectOptions, PgConnection, PgPool};
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

/// The runtime's locks: one per process.
pub static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);

/// The most lock connections a replica has open at once: part of what it asks of Postgres, with its pool.
pub const CONNECTIONS: usize = 8;

/// The locks of one process. Tests make one per replica they play.
pub struct Locks {
    local: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    connections: Arc<Semaphore>,
}

impl Default for Locks {
    fn default() -> Self {
        Self {
            local: StdMutex::default(),
            connections: Arc::new(Semaphore::new(CONNECTIONS)),
        }
    }
}

/// A lock that's held until it's dropped, which closes its connection.
pub struct Held {
    _conn: PgConnection,
    _connection: OwnedSemaphorePermit,
    _local: OwnedMutexGuard<()>,
}

impl Locks {
    /// Waits for `key`'s lock, across replicas, and holds it.
    ///
    /// While another replica holds the key, this one waits with no connection: it tries the key on a connection of its
    /// own, and if it's taken, closes that and lets go of its turn at [`CONNECTIONS`] before trying again. A waiter
    /// that kept its connection would keep it from the holders here, and a holder that takes a second lock, as an
    /// estimate pass does a judgement's, could then wait on waiters that wait on it.
    pub async fn lock(&self, db: &PgPool, key: &str) -> sqlx::Result<Held> {
        let local = {
            let mut held = self.local.lock().unwrap();
            // Keys nobody holds or waits on aren't kept.
            held.retain(|_, lock| Arc::strong_count(lock) > 1);
            held.entry(key.to_owned()).or_default().clone()
        };
        let local = local.lock_owned().await;
        let mut pause = RETRY_FIRST;
        loop {
            let connection = self
                .connections
                .clone()
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            let mut conn = db.connect_options().connect().await?;
            let taken: bool =
                sqlx::query_scalar("select pg_try_advisory_lock(hashtextextended($1, 0))")
                    .bind(key)
                    .fetch_one(&mut conn)
                    .await?;
            if taken {
                return Ok(Held {
                    _conn: conn,
                    _connection: connection,
                    _local: local,
                });
            }
            drop(conn);
            drop(connection);
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(RETRY_MOST);
        }
    }
}

/// How long a waiter first waits before trying a key another replica holds again, doubling up to [`RETRY_MOST`].
const RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(50);
const RETRY_MOST: std::time::Duration = std::time::Duration::from_secs(1);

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

    /// More keys locked at once than the pool has connections still leave it to the work done under them, and no more
    /// than [`CONNECTIONS`] lock connections are open at once.
    #[sqlx::test]
    async fn locks_on_many_keys_leave_the_pool_to_the_work_and_postgres_room(db: PgPool) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        let locks = Arc::new(Locks::default());
        let (holding, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let all = futures::future::join_all((0..2 * CONNECTIONS).map(|i| {
            let (locks, pool) = (locks.clone(), pool.clone());
            let (holding, most) = (holding.clone(), most.clone());
            async move {
                let held = locks.lock(&pool, &format!("key {i}")).await.unwrap();
                let now = holding.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                sqlx::query("select pg_sleep(0.05)")
                    .execute(&pool)
                    .await
                    .unwrap();
                holding.fetch_sub(1, Ordering::SeqCst);
                drop(held);
            }
        }));
        tokio::time::timeout(Duration::from_secs(20), all)
            .await
            .expect("every holder got on with its work");
        let most = most.load(Ordering::SeqCst);
        assert!(most <= CONNECTIONS, "{most} lock connections at once");
    }

    /// Waiting on keys another replica holds takes none of this replica's lock connections, so a holder here can still
    /// take another key, however many it waits on.
    #[sqlx::test]
    async fn waiting_on_keys_held_elsewhere_leaves_the_connections_to_holders(db: PgPool) {
        let (a, b) = (Arc::new(Locks::default()), Locks::default());
        let mut held = Vec::new();
        for i in 0..CONNECTIONS {
            held.push(b.lock(&db, &format!("key {i}")).await.unwrap());
        }
        let waiting: Vec<_> = (0..CONNECTIONS)
            .map(|i| {
                let (a, db) = (a.clone(), db.clone());
                tokio::spawn(async move { a.lock(&db, &format!("key {i}")).await.map(drop) })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        tokio::time::timeout(Duration::from_secs(5), a.lock(&db, "free"))
            .await
            .expect("a holder here takes another key")
            .unwrap();
        assert!(waiting.iter().all(|w| !w.is_finished()));
        drop(held);
        for waiting in waiting {
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("each gets its key once it's let go")
                .unwrap()
                .unwrap();
        }
    }
}
