//! Claims on the rows background loops act on (ADR 38, class 2), kept in `row_claims` for the loops whose rows have
//! no claim columns of their own: every replica runs the loop, and acts only on the rows it claimed. A claim lapses
//! with its replica's heartbeat, so a dead replica's rows are taken by another, and is deleted when its loop is done
//! with the row. Its number is checked where an outcome is recorded that a stale worker could set back ([`holds`]).

use std::collections::HashMap;

use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres};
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
/// a time, so one it holds is left from a pass that couldn't let it go. A key given more than once is claimed once.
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
        "insert into row_claims (kind, key, claimed_by) select distinct $1, key, $2 from unnest($3::text[]) key \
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

/// Acts, one at a time, on each row `list` gives that this replica claims under `kind` (ADR 38, class 2), and lets each
/// claim go once it's done: another replica running the same loop acts on the others. `key` names a row as its claim
/// does. The rows are listed again once claimed, and only those still listed are acted on: one another replica finished
/// between the first listing and the claim isn't acted on again. A claim left by an error letting it go lapses with the
/// replica, or is taken again by its next pass. `act` gets the claim's number, for an outcome it records under it
/// ([`holds`]).
pub async fn each_claimed<T, L, LFut, K, F, Fut>(
    db: &PgPool,
    replica: Uuid,
    kind: &str,
    list: L,
    key: K,
    mut act: F,
) where
    L: Fn() -> LFut,
    LFut: std::future::Future<Output = anyhow::Result<Vec<T>>>,
    K: Fn(&T) -> String,
    F: FnMut(T, i64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let listed = match list().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(kind, error = %e, "listing rows to act on");
            return;
        }
    };
    if listed.is_empty() {
        return;
    }
    let keys: Vec<String> = listed.iter().map(&key).collect();
    let mut claimed = match take(db, kind, &keys, replica).await {
        Ok(claimed) => claimed,
        Err(e) => {
            tracing::warn!(kind, error = %e, "claiming rows to act on; the next pass tries again");
            return;
        }
    };
    if !claimed.is_empty() {
        match list().await {
            Ok(rows) => {
                for row in rows {
                    let key = key(&row);
                    let Some(claim) = claimed.remove(&key) else {
                        continue;
                    };
                    // Under the row's lock too, which a paused worker keeps: a newer claim's worker leaves the row
                    // until it's done, rather than acting beside it.
                    match Lock::take(db, kind, &key).await {
                        Ok(Some(lock)) => {
                            act(row, claim).await;
                            lock.release().await;
                        }
                        Ok(None) => tracing::info!(
                            kind,
                            key,
                            "a row's earlier worker is still acting on it; left for now"
                        ),
                        Err(e) => tracing::warn!(kind, key, error = %e, "taking a row's lock"),
                    }
                    let_go(db, kind, &key, claim).await;
                }
            }
            Err(e) => tracing::warn!(kind, error = %e, "listing claimed rows to act on"),
        }
    }
    // Claimed, and no longer listed.
    for (key, claim) in claimed {
        let_go(db, kind, &key, claim).await;
    }
}

async fn let_go(db: &PgPool, kind: &str, key: &str, claim: i64) {
    if let Err(e) = release(db, kind, key, claim).await {
        tracing::warn!(kind, key, error = %e, "letting go of a claim on a row");
    }
}

/// A row's advisory lock, held on a connection of its own for as long as its worker acts on it (ADR 38: "a lock that
/// a pause can't lose"). A claim lapses with its replica's heartbeat while a paused worker may still act; the lock goes
/// only with its connection, so the worker of a newer claim can't act beside one that paused, or one still finishing
/// while its replica stops.
struct Lock(Option<PoolConnection<Postgres>>);

/// The lock of row `$1`.
const LOCK: &str = "hashtextextended('sloppod.row:' || $1, 0)";

impl Lock {
    async fn take(db: &PgPool, kind: &str, key: &str) -> sqlx::Result<Option<Self>> {
        let mut conn = db.acquire().await?;
        let locked: bool = sqlx::query_scalar(AssertSqlSafe(format!(
            "select pg_try_advisory_lock({LOCK})"
        )))
        .bind(format!("{kind}:{key}"))
        .fetch_one(&mut *conn)
        .await?;
        Ok(locked.then_some(Self(Some(conn))))
    }

    async fn release(mut self) {
        let Some(mut conn) = self.0.take() else {
            return;
        };
        let unlocked = sqlx::query("select pg_advisory_unlock_all()")
            .execute(&mut *conn)
            .await;
        if unlocked.is_err() {
            // The lock goes with the connection, rather than back to the pool with it.
            drop(conn.detach());
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Dropped without being released (its worker was cancelled): closed, so the lock goes with it.
        if let Some(conn) = self.0.take() {
            drop(conn.detach());
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use sqlx::PgPool;
    use uuid::Uuid;

    /// Runs one pass of a loop on two replicas at once, over what `list` gives under `kind` as the loop does, acting
    /// slowly enough that the passes overlap; says how many times each row was acted on, by its key.
    pub async fn two_runners<T, L, LFut, K>(
        db: &PgPool,
        kind: &str,
        list: L,
        key: K,
    ) -> HashMap<String, usize>
    where
        L: Fn() -> LFut,
        LFut: std::future::Future<Output = anyhow::Result<Vec<T>>>,
        K: Fn(&T) -> String + Copy,
    {
        let acted = Mutex::new(HashMap::<String, usize>::new());
        let pass = |replica: Uuid| {
            let (acted, list) = (&acted, &list);
            async move {
                crate::replicas::register(db, replica, None).await.unwrap();
                super::each_claimed(db, replica, kind, list, key, |row, _| async move {
                    *acted.lock().unwrap().entry(key(&row)).or_default() += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                })
                .await;
            }
        };
        tokio::join!(pass(Uuid::now_v7()), pass(Uuid::now_v7()));
        acted.into_inner().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_act_on_each_row_once(db: PgPool) {
        let rows: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let list = || async { Ok(rows.clone()) };
        let acted = test_util::two_runners(&db, "k", list, |row: &String| row.clone()).await;
        assert_eq!(acted.len(), rows.len());
        assert!(acted.values().all(|n| *n == 1), "{acted:?}");
        let left: i64 = sqlx::query_scalar("select count(*) from row_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0, "every claim let go");
    }

    /// A row another replica finished after this one listed it, and before it claimed it, isn't acted on again.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_finished_before_it_was_claimed_is_left(db: PgPool) {
        let replica = Uuid::now_v7();
        replicas::register(&db, replica, None).await.unwrap();
        let listed = AtomicUsize::new(0);
        // Listed first with the row, then, once claimed, without it: the other replica finished it in between.
        let list = || async {
            Ok(match listed.fetch_add(1, Ordering::Relaxed) {
                0 => vec!["done", "open"],
                _ => vec!["open"],
            })
        };
        let acted = Mutex::new(Vec::new());
        each_claimed(
            &db,
            replica,
            "k",
            list,
            |row: &&str| (*row).to_owned(),
            |row, _| {
                acted.lock().unwrap().push(row);
                async {}
            },
        )
        .await;
        assert_eq!(*acted.lock().unwrap(), ["open"]);
        let left: i64 = sqlx::query_scalar("select count(*) from row_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0, "the claim on the row no longer listed let go too");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_key_given_twice_is_claimed_once(db: PgPool) {
        let a = replica(&db).await;
        let got = take(&db, "k", &keys(&["one", "two", "one"]), a)
            .await
            .unwrap();
        assert_eq!(got.len(), 2);
    }

    /// A worker that paused past its claim keeps its row's lock, so the replica that claims the row since leaves it
    /// until the worker is done, rather than acting beside it.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_a_paused_worker_still_acts_on_is_left(db: PgPool) {
        let (paused, other) = (replica(&db).await, replica(&db).await);
        let one = || async { Ok(vec!["one"]) };
        let key = |row: &&str| (*row).to_owned();
        let held = Lock::take(&db, "k", "one").await.unwrap().unwrap();
        take(&db, "k", &keys(&["one"]), paused).await.unwrap();
        lapse(&db, paused).await;

        let acted = AtomicUsize::new(0);
        let count = |_, _| {
            acted.fetch_add(1, Ordering::Relaxed);
            async {}
        };
        each_claimed(&db, other, "k", one, key, count).await;
        assert_eq!(
            acted.load(Ordering::Relaxed),
            0,
            "left while its lock is held"
        );

        held.release().await;
        each_claimed(&db, other, "k", one, key, count).await;
        assert_eq!(acted.load(Ordering::Relaxed), 1, "acted on once it's free");
    }
}
