//! This process as one of the runtime's replicas (ADR 38): its row in `runtime_replicas`, kept alive by a heartbeat
//! and deleted when it stops.

use std::net::IpAddr;

use sloppod_db::replicas;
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
    if let Err(e) = replicas::deregister(db, id).await {
        tracing::warn!(replica = %id, error = %e, "deregistering the runtime replica; it lapses with its heartbeat");
    }
}

/// Deletes the rows of replicas long dead.
pub async fn forget_dead(db: &PgPool) {
    if let Err(e) = replicas::forget_dead(db).await {
        tracing::warn!(error = %e, "forgetting dead runtime replicas");
    }
}

/// Marks the replica as draining, as it starts to stop.
pub async fn drain(db: &PgPool, id: Uuid) {
    if let Err(e) = replicas::drain(db, id).await {
        tracing::warn!(replica = %id, error = %e, "marking the runtime replica as draining");
    }
}
