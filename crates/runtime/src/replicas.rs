//! This process as one of the runtime's replicas (ADR 38): its row in `runtime_replicas`, kept alive by a heartbeat
//! and deleted when it stops.

use std::net::IpAddr;

use sloppod_db::{claims, replicas};
use sqlx::PgPool;
use uuid::Uuid;

/// Registers the replica, trying again until the database takes it, as startup's other steps do.
pub async fn register(db: &PgPool, id: Uuid, address: Option<IpAddr>) {
    while let Err(e) = replicas::register(db, id, address).await {
        tracing::error!(error = %e, "registering the runtime replica; trying again");
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
    tracing::info!(replica = %id, "registered the runtime replica");
}

/// Writes the replica's heartbeat every few seconds, for as long as the runtime runs. A row that's gone (forgotten
/// after the replica was long taken for dead) is written again.
pub async fn heartbeat(db: PgPool, id: Uuid, address: Option<IpAddr>) {
    let mut every = tokio::time::interval(replicas::HEARTBEAT_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let written = match replicas::heartbeat(&db, id).await {
            Ok(true) => Ok(()),
            Ok(false) => replicas::register(&db, id, address).await,
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            tracing::warn!(replica = %id, error = %e, "writing the runtime replica's heartbeat");
        }
    }
}

/// Deletes the replica's row as it stops, so what it held is free at once.
pub async fn deregister(db: &PgPool, id: Uuid) {
    match tokio::time::timeout(STOPPING_WAIT, replicas::deregister(db, id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(replica = %id, error = %e, "deregistering the runtime replica; it lapses with its heartbeat");
        }
        Err(_) => {
            tracing::warn!(replica = %id, "deregistering the runtime replica timed out; it lapses with its heartbeat");
        }
    }
}

/// Deletes the rows of replicas long dead, and the claims dead replicas left on rows no loop took over.
pub async fn forget_dead(db: &PgPool) {
    if let Err(e) = replicas::forget_dead(db).await {
        tracing::warn!(error = %e, "forgetting dead runtime replicas");
    }
    if let Err(e) = claims::forget_lapsed(db).await {
        tracing::warn!(error = %e, "forgetting the claims of dead runtime replicas");
    }
}

/// Marks the replica as draining, as it starts to stop.
pub async fn drain(db: PgPool, id: Uuid) {
    match tokio::time::timeout(STOPPING_WAIT, replicas::drain(&db, id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(replica = %id, error = %e, "marking the runtime replica as draining");
        }
        Err(_) => {
            tracing::warn!(replica = %id, "marking the runtime replica as draining timed out")
        }
    }
}

/// How long a stopping replica waits for the database to take its row's changes: the pod's grace period is for model
/// answers to finish and traces to go out.
const STOPPING_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Acts, one at a time, on each row `list` gives that this replica claims under `kind` (ADR 38, class 2), and lets each
/// claim go once it's done: another replica running the same loop acts on the others. `key` names a row as its claim
/// does. The rows are listed again once claimed, and only those still listed are acted on: one another replica finished
/// between the first listing and the claim isn't acted on again. A claim left by an error letting it go lapses with the
/// replica, or is taken again by its next pass.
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
    F: FnMut(T) -> Fut,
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
    let mut claimed = match claims::take(db, kind, &keys, replica).await {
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
                    act(row).await;
                    release(db, kind, &key, claim).await;
                }
            }
            Err(e) => tracing::warn!(kind, error = %e, "listing claimed rows to act on"),
        }
    }
    // Claimed, and no longer listed.
    for (key, claim) in claimed {
        release(db, kind, &key, claim).await;
    }
}

async fn release(db: &PgPool, kind: &str, key: &str, claim: i64) {
    if let Err(e) = claims::release(db, kind, key, claim).await {
        tracing::warn!(kind, key, error = %e, "letting go of a claim on a row");
    }
}

#[cfg(test)]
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
                sloppod_db::replicas::register(db, replica, None)
                    .await
                    .unwrap();
                super::each_claimed(db, replica, kind, list, key, |row| async move {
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
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;

    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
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
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn a_row_finished_before_it_was_claimed_is_left(db: PgPool) {
        let replica = Uuid::now_v7();
        sloppod_db::replicas::register(&db, replica, None)
            .await
            .unwrap();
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
            |row| {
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
}
