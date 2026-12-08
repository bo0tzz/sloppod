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
