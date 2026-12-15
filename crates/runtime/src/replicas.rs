//! This process as one of the runtime's replicas (ADR 38): its row in `runtime_replicas`, kept alive by a heartbeat
//! and deleted when it stops.

use std::net::IpAddr;
use std::sync::Arc;

use sloppod_db::{claims, replicas};
use sloppod_session::session::Hub;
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
/// after the replica was long taken for dead) is written again. Once [`replicas::STEP_DOWN_AFTER`] has passed since the
/// last heartbeat written, the hub stops acting as any session's owner (ADR 38), before the others may take this replica
/// for dead and claim its sessions: on that deadline, whether or not an attempt is still under way, and also when an
/// attempt succeeds only after it, as after the process was paused. It owns sessions again once a heartbeat is written
/// in time after that.
pub async fn heartbeat(db: PgPool, id: Uuid, address: Option<IpAddr>, hub: Arc<Hub>) {
    let mut every = tokio::time::interval(replicas::HEARTBEAT_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut written_at = tokio::time::Instant::now();
    let mut stepped_down = false;
    let step_down = |hub: &Hub, why: &str| {
        let dropped = hub.step_down();
        tracing::error!(replica = %id, dropped, why, "stopped owning sessions");
    };
    loop {
        let deadline = written_at + replicas::STEP_DOWN_AFTER;
        tokio::select! {
            _ = every.tick() => {}
            _ = tokio::time::sleep_until(deadline), if !stepped_down => {
                stepped_down = true;
                step_down(&hub, "no heartbeat written in time");
                continue;
            }
        }
        let attempt = tokio::time::timeout(replicas::HEARTBEAT_EVERY, async {
            match replicas::heartbeat(&db, id).await {
                Ok(true) => {
                    // Apart from the heartbeat, so a slow database doesn't hold up the next one.
                    if RELINK.load(std::sync::atomic::Ordering::SeqCst) {
                        let (db, hub) = (db.clone(), hub.clone());
                        tokio::spawn(async move {
                            let bounded = tokio::time::timeout(
                                replicas::HEARTBEAT_EVERY,
                                relink(&db, id, &hub),
                            );
                            if bounded.await.is_err() {
                                tracing::warn!(replica = %id, "marking the runtime replica as accepting links again timed out");
                            }
                        });
                    }
                    Ok(())
                }
                // On a task of its own, which the attempt's timeout only stops waiting for: the lock is held until
                // the database answers, so a commit still under way lands before the hub starts draining, unless it
                // takes longer than the drain waits for it; the row is written as accepting no links, so then it
                // isn't a target for the others' hand-offs either.
                Ok(false) => {
                    let (db, hub) = (db.clone(), hub.clone());
                    tokio::spawn(async move {
                        let _registering = REGISTERING.lock().await;
                        // One queued behind an earlier attempt's, which may have written the row since: writing it
                        // again would drop the leases taken after that.
                        if DEREGISTERED.load(std::sync::atomic::Ordering::SeqCst)
                            || replicas::heartbeat(&db, id).await?
                        {
                            return Ok(());
                        }
                        replicas::register_as(&db, id, address, hub.draining()).await?;
                        if !LISTENING.load(std::sync::atomic::Ordering::SeqCst) {
                            return Ok(());
                        }
                        // Until it's marked, each heartbeat tries again ([`relink`]).
                        RELINK.store(true, std::sync::atomic::Ordering::SeqCst);
                        accept_links_unless_stopping(&db, id, &hub).await?;
                        RELINK.store(false, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    })
                    .await
                    .unwrap_or_else(|e| Err(sqlx::Error::Protocol(e.to_string())))
                }
                Err(e) => Err(e),
            }
        });
        tokio::pin!(attempt);
        let written = loop {
            tokio::select! {
                written = &mut attempt => break written,
                _ = tokio::time::sleep_until(deadline), if !stepped_down => {
                    stepped_down = true;
                    step_down(&hub, "no heartbeat written in time");
                }
            }
        };
        match written {
            Ok(Ok(())) if written_at.elapsed() >= replicas::STEP_DOWN_AFTER => {
                // Written too late to have kept the leases: the others may have taken this replica for dead, and its
                // leases were dropped as the heartbeat came back. It steps down if it hasn't, and owns sessions again
                // from the next heartbeat in time.
                if !stepped_down {
                    stepped_down = true;
                    step_down(&hub, "heartbeat written after its deadline");
                }
                written_at = tokio::time::Instant::now();
            }
            Ok(Ok(())) => {
                written_at = tokio::time::Instant::now();
                if std::mem::take(&mut stepped_down) {
                    tracing::info!(replica = %id, "heartbeat written again; owning sessions again");
                    let hub = hub.clone();
                    tokio::spawn(async move { hub.recover().await });
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(replica = %id, error = %e, "writing the runtime replica's heartbeat");
            }
            Err(_) => {
                tracing::warn!(replica = %id, "writing the runtime replica's heartbeat timed out");
            }
        }
    }
}

/// The replica has bound the listener supervisors link to (ADR 38, "Deploys"): from now on other replicas may hand it
/// sessions as they drain, unless it's draining itself. Until then a supervisor sent here would wait for startup to
/// finish. Tries until the database takes it, as startup's other steps do.
pub async fn listening(db: &PgPool, id: Uuid, hub: &Hub) {
    LISTENING.store(true, std::sync::atomic::Ordering::SeqCst);
    loop {
        let registering = REGISTERING.lock().await;
        if DEREGISTERED.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match accept_links_unless_stopping(db, id, hub).await {
            Ok(()) => return,
            Err(e) => {
                tracing::error!(error = %e, "marking the runtime replica as accepting links; trying again")
            }
        }
        drop(registering);
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Marks the replica's row as accepting links again after writing it again failed to ([`RELINK`]), as a heartbeat
/// finds the row there. A failure is left to the next heartbeat.
async fn relink(db: &PgPool, id: Uuid, hub: &Hub) {
    let _registering = REGISTERING.lock().await;
    if !RELINK.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    match accept_links_unless_stopping(db, id, hub).await {
        Ok(()) => RELINK.store(false, std::sync::atomic::Ordering::SeqCst),
        Err(e) => {
            tracing::warn!(replica = %id, error = %e, "marking the runtime replica as accepting links again")
        }
    }
}

/// Marks the replica's row as accepting links, unless the replica has started to stop ([`Hub::stopping`]). Called
/// under [`REGISTERING`], with its row written by then: if the replica starts to stop after this looked,
/// [`start_draining`] marks the row as accepting no links after this, under the same lock. A row written again after
/// it was forgotten, whose commit the drain didn't wait for, lands accepting no links, and this finds the replica
/// stopping.
pub(crate) async fn accept_links_unless_stopping(
    db: &PgPool,
    id: Uuid,
    hub: &Hub,
) -> sqlx::Result<()> {
    if hub.stopping() {
        return Ok(());
    }
    replicas::accept_links(db, id).await.map(|_| ())
}

/// Deletes the replica's row as it stops, so what it held is free at once.
pub async fn deregister(db: &PgPool, id: Uuid) {
    // A writing of the row again still queued writes nothing from here; one under way is waited for, and if it doesn't
    // finish in time the row is left to lapse, since it could land after the delete.
    DEREGISTERED.store(true, std::sync::atomic::Ordering::SeqCst);
    let Ok(_registering) = tokio::time::timeout(STOPPING_WAIT, REGISTERING.lock()).await else {
        tracing::warn!(replica = %id, "writing the runtime replica's row again is still under way; it lapses with its heartbeat");
        return;
    };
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

/// Held while the heartbeat writes the replica's row again, and while the hub starts to drain ([`start_draining`]): a row
/// written as not draining is in before the hub drains, so marking it draining finds it.
static REGISTERING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Set once the replica has bound the listener supervisors link to ([`listening`]): a row written again from then on
/// accepts links again.
static LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set while a row written again is still to be marked as accepting links: a heartbeat that finds the row marks it
/// ([`relink`]).
static RELINK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set as the replica deletes its row ([`deregister`]): a writing of it again still queued then writes nothing.
static DEREGISTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the hub draining (ADR 38, "Deploys"). First the replica stops taking sessions from the others' hand-offs,
/// and work that may need to claim a session, such as ending a wait and telling its session, stops starting
/// ([`Hub::hold_off_drain`]). The work under way is let finish, for up to [`HOLDS_WAIT`], while the hub can still claim
/// the sessions it needs. Then the hub drains, after any writing of the replica's row again that read it as not
/// draining yet. One the database takes longer than [`STOPPING_WAIT`] over isn't waited for: the hub drains anyway,
/// and if that row lands after [`drain`] last tries, the replica isn't marked and hands nothing off; the row doesn't
/// make it a target for the others' hand-offs, since it's written as accepting no links, and
/// [`accept_links_unless_stopping`] finds the replica stopping.
pub async fn start_draining(hub: &Hub, db: &PgPool, id: Uuid) {
    hub.close_holds();
    {
        let _registering = tokio::time::timeout(STOPPING_WAIT, REGISTERING.lock()).await;
        match tokio::time::timeout(STOPPING_WAIT, replicas::refuse_links(db, id)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(replica = %id, error = %e, "marking the runtime replica as accepting no links")
            }
            Err(_) => {
                tracing::warn!(replica = %id, "marking the runtime replica as accepting no links timed out")
            }
        }
    }
    if !hub.holds_ended(HOLDS_WAIT).await {
        tracing::warn!(
            "work that ends waits is still under way; draining anyway, and other replicas tell what it ended"
        );
    }
    let _registering = tokio::time::timeout(STOPPING_WAIT, REGISTERING.lock()).await;
    hub.drain();
}

/// How long the drain lets work that may claim sessions finish first ([`start_draining`]).
const HOLDS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Marks the replica as draining, as it starts to stop, trying again for a few seconds; says whether its row has the
/// mark. Without it the other replicas don't know to wait for its hand-offs, so it hands none off (ADR 38).
pub async fn drain(db: PgPool, id: Uuid) -> bool {
    let until = tokio::time::Instant::now() + STOPPING_WAIT;
    loop {
        match tokio::time::timeout_at(until, replicas::drain(&db, id)).await {
            Ok(Ok(true)) => return true,
            // Its row went while its heartbeat was down: the heartbeat writes it again, marked draining, and this tries
            // again.
            Ok(Ok(false)) => {
                tracing::warn!(replica = %id, "no row to mark as draining yet");
            }
            Ok(Err(e)) => {
                tracing::warn!(replica = %id, error = %e, "marking the runtime replica as draining");
            }
            Err(_) => {
                tracing::warn!(replica = %id, "marking the runtime replica as draining timed out");
                return false;
            }
        }
        if tokio::time::Instant::now() + DRAIN_RETRY >= until {
            return false;
        }
        tokio::time::sleep(DRAIN_RETRY).await;
    }
}

/// How long a replica waits before it tries marking itself draining again.
const DRAIN_RETRY: std::time::Duration = std::time::Duration::from_millis(250);

/// How long a stopping replica waits for the database to take its row's changes: the pod's grace period is for model
/// answers to finish and traces to go out.
const STOPPING_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

#[cfg(test)]
mod tests {
    use super::*;

    fn hub(db: &PgPool) -> Hub {
        Hub::new(Arc::new(crate::store::PgStore(db.clone())))
    }

    /// A forgotten replica's row written again, whose commit stalled until after the drain stopped waiting for it and
    /// gave up marking it (ADR 38): it lands as not draining, but no other replica hands it a session.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_written_again_as_the_replica_drains_is_no_target(db: PgPool) {
        let ip = |n: u8| Some(IpAddr::from([10, 0, 0, n]));
        let (me, other) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, other, ip(1)).await.unwrap();
        let hub = hub(&db);
        // The writing read the hub as not draining; the hub drained, and found no row to mark, before it landed.
        hub.drain();
        assert!(!replicas::drain(&db, me).await.unwrap());
        replicas::register_as(&db, me, ip(2), false).await.unwrap();
        accept_links_unless_stopping(&db, me, &hub).await.unwrap();
        assert_eq!(
            sloppod_db::owners::fewest_owned(&db, other).await.unwrap(),
            None
        );

        // One that isn't draining is a target once its row is written again.
        let up = self::hub(&db);
        replicas::register_as(&db, me, ip(2), false).await.unwrap();
        accept_links_unless_stopping(&db, me, &up).await.unwrap();
        assert_eq!(
            sloppod_db::owners::fewest_owned(&db, other).await.unwrap(),
            Some((me, "10.0.0.2".into()))
        );
    }

    /// A row written again whose marking as accepting links failed is marked by a later heartbeat that finds it there.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_heartbeat_marks_a_row_written_again_that_wasnt_marked(db: PgPool) {
        let (me, other) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, other, Some(IpAddr::from([10, 0, 0, 1])))
            .await
            .unwrap();
        replicas::register_as(&db, me, Some(IpAddr::from([10, 0, 0, 2])), false)
            .await
            .unwrap();
        RELINK.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            sloppod_db::owners::fewest_owned(&db, other).await.unwrap(),
            None
        );
        assert!(replicas::heartbeat(&db, me).await.unwrap());
        relink(&db, me, &hub(&db)).await;
        assert!(!RELINK.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            sloppod_db::owners::fewest_owned(&db, other).await.unwrap(),
            Some((me, "10.0.0.2".into()))
        );
    }
}
