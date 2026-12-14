//! Session leases (ADR 38): which replica owns each session, holding its live state and writing it. A lease is held
//! while its replica is alive, with no renewal of its own: the replica's heartbeat keeps all its leases. Each claim adds
//! one to the lease's epoch, and the owner's writes of the session's state (its queue, its event log, its phase) carry
//! the epoch it holds and do nothing once that's no longer current ([`hold`]), so two replicas that both think they own
//! a session can't both write it.

use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::replicas::{self, DEAD_AFTER};

/// The lease a write of a session's state is made under: the replica that holds it, and the epoch it claimed it at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    pub replica: Uuid,
    pub epoch: i64,
}

/// What came of a write made under a session's lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fenced<T> {
    /// The lease was current, and the write was made.
    Written(T),
    /// Another replica claimed the session since, or the lease was released: nothing was written.
    Stale,
}

impl<T> Fenced<T> {
    /// What was written; `None` when the lease was stale.
    pub fn written(self) -> Option<T> {
        match self {
            Fenced::Written(t) => Some(t),
            Fenced::Stale => None,
        }
    }
}

/// SQL that inserts `$1`'s lease for `$2` at epoch 1, or claims it at the next epoch where `condition` holds of the
/// row there, provided `$2` is alive itself (`$3` is [`DEAD_AFTER`] in seconds); returns the epoch.
fn claiming(condition: &str) -> String {
    format!(
        "insert into session_owners (session_id, replica_id, epoch)
         select $1, $2, 1 where exists (select 1 from runtime_replicas r
             where r.id = $2 and r.heartbeat_at > now() - make_interval(secs => $3))
         on conflict (session_id) do update
             set replica_id = excluded.replica_id, epoch = session_owners.epoch + 1, claimed_at = now()
             where {condition}
         returning epoch"
    )
}

/// Claims session `session` for `replica`: takes its lease if nobody holds it, it was released, or its replica is
/// dead, or claims it again if `replica` holds it already. Either way the epoch goes up, so writes under an earlier
/// claim of the replica's own (an entry it dropped while a write of it was still on its way) are stale too. Returns the
/// new epoch, or `None` if another live replica holds it, or `replica` doesn't count as alive itself.
pub async fn claim(db: &PgPool, session: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
    let condition = format!(
        "session_owners.replica_id = excluded.replica_id or {}",
        replicas::lapsed("session_owners.replica_id", "$3")
    );
    sqlx::query_scalar(AssertSqlSafe(claiming(&condition)))
        .bind(session)
        .bind(replica)
        .bind(DEAD_AFTER.as_secs_f64())
        .fetch_optional(db)
        .await
}

/// Takes session `session`'s lease for `replica` whoever holds it, at the next epoch: for a session this replica has
/// to own though another live replica does, as a supervisor that can't be redirected is owned where it links (ADR 38).
/// `None` only if `replica` doesn't count as alive itself.
pub async fn take_over(db: &PgPool, session: Uuid, replica: Uuid) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(AssertSqlSafe(claiming("true")))
        .bind(session)
        .bind(replica)
        .bind(DEAD_AFTER.as_secs_f64())
        .fetch_optional(db)
        .await
}

/// The live replica that owns session `session`, and the epoch it holds; `None` when nobody does.
pub async fn owner(db: &PgPool, session: Uuid) -> sqlx::Result<Option<(Uuid, i64)>> {
    sqlx::query_as(
        "select o.replica_id, o.epoch from session_owners o join runtime_replicas r on r.id = o.replica_id
         where o.session_id = $1 and r.heartbeat_at > now() - make_interval(secs => $2)",
    )
    .bind(session)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// The address of the live replica other than `replica` that owns session `session`, where its supervisor is to be
/// redirected (ADR 38); `None` when nobody else does, the owner is draining, or it didn't say its address.
pub async fn owned_elsewhere(
    db: &PgPool,
    session: Uuid,
    replica: Uuid,
) -> sqlx::Result<Option<String>> {
    let address: Option<Option<String>> = sqlx::query_scalar(
        "select r.address from session_owners o join runtime_replicas r on r.id = o.replica_id
         where o.session_id = $1 and o.replica_id <> $2 and not r.draining and r.heartbeat_at > now() - make_interval(secs => $3)",
    )
    .bind(session)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await?;
    Ok(address.flatten())
}

/// [`take_over`] only from a holder a supervisor can't be redirected to ([`owned_unaddressed`]): one that gave no address
/// and isn't draining. The lease's row is locked, then its holder's replica row, and both are read as they are then and
/// held through the takeover, so a hand-off that moved the lease meanwhile, or a holder that starts draining, is
/// ordered before it or after it (ADR 38). It claims as [`claim`] does too. `None` if it takes nothing.
pub async fn take_over_unaddressed(
    db: &PgPool,
    session: Uuid,
    replica: Uuid,
) -> sqlx::Result<Option<i64>> {
    let mut tx = db.begin().await?;
    sqlx::query("set local lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    let holder: Option<Option<Uuid>> = sqlx::query_scalar(
        "select replica_id from session_owners where session_id = $1 for update",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(Some(holder)) = holder.filter(|h| *h != Some(replica)) {
        let state: Option<(bool, bool, bool)> = sqlx::query_as(
            "select draining, address is null, heartbeat_at > now() - make_interval(secs => $2)
             from runtime_replicas where id = $1 for share",
        )
        .bind(holder)
        .bind(DEAD_AFTER.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
        let takeable = match state {
            None | Some((_, _, false)) => true,
            Some((draining, unaddressed, true)) => !draining && unaddressed,
        };
        if !takeable {
            return Ok(None);
        }
    }
    let epoch = sqlx::query_scalar(AssertSqlSafe(claiming("true")))
        .bind(session)
        .bind(replica)
        .bind(DEAD_AFTER.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(epoch)
}

/// Whether a live replica other than `replica` that isn't draining, and gave no address to redirect to, owns session
/// `session`: a supervisor can't be sent there, so the replica it reached takes the session over (ADR 38).
pub async fn owned_unaddressed(db: &PgPool, session: Uuid, replica: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from session_owners o join runtime_replicas r on r.id = o.replica_id
         where o.session_id = $1 and o.replica_id <> $2 and not r.draining and r.address is null
         and r.heartbeat_at > now() - make_interval(secs => $3))",
    )
    .bind(session)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_one(db)
    .await
}

/// Whether a live replica other than `replica` that is draining owns session `session`: it's handing the session off
/// (ADR 38, "Deploys"), and its lease moves once the session's link there has closed.
pub async fn draining_elsewhere(db: &PgPool, session: Uuid, replica: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from session_owners o join runtime_replicas r on r.id = o.replica_id
         where o.session_id = $1 and o.replica_id <> $2 and r.draining and r.heartbeat_at > now() - make_interval(secs => $3))",
    )
    .bind(session)
    .bind(replica)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_one(db)
    .await
}

/// Whether `fence` is still session `session`'s lease: nobody claimed it since and it wasn't released.
pub async fn current(db: &PgPool, session: Uuid, fence: Fence) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from session_owners where session_id = $1 and replica_id = $2 and epoch = $3)",
    )
    .bind(session)
    .bind(fence.replica)
    .bind(fence.epoch)
    .fetch_one(db)
    .await
}

/// Inside a transaction that writes session `session`'s state: whether `fence` is still its lease, holding the lease
/// until the transaction ends, so nobody can claim it in between and read the state before the write lands. The write
/// is to be made only if so.
pub async fn hold(
    conn: &mut sqlx::PgConnection,
    session: Uuid,
    fence: Fence,
) -> sqlx::Result<bool> {
    let held: Option<i32> = sqlx::query_scalar(
        "select 1 from session_owners where session_id = $1 and replica_id = $2 and epoch = $3 for share",
    )
    .bind(session)
    .bind(fence.replica)
    .bind(fence.epoch)
    .fetch_optional(conn)
    .await?;
    Ok(held.is_some())
}

/// Claims session `session` again for the replica of `fence`, at the next epoch, if nobody claimed it since `fence`:
/// it still holds it, or its lease was dropped as its heartbeat came back late, at that epoch. For a replica that
/// stepped down and kept what it held of the session, which is still current only then. `None` if another claim came
/// between.
pub async fn reclaim(db: &PgPool, session: Uuid, fence: Fence) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "update session_owners set replica_id = $2, epoch = epoch + 1, claimed_at = now()
         where session_id = $1 and epoch = $3 and (replica_id = $2 or replica_id is null)
         returning epoch",
    )
    .bind(session)
    .bind(fence.replica)
    .bind(fence.epoch)
    .fetch_optional(db)
    .await
}

/// Releases session `session`'s lease, if `fence` is still it, as its owner drops a quiet session: the next replica
/// that needs the session claims it at once. Says whether it was released.
pub async fn release(db: &PgPool, session: Uuid, fence: Fence) -> sqlx::Result<bool> {
    let released = sqlx::query(
        "update session_owners set replica_id = null
         where session_id = $1 and replica_id = $2 and epoch = $3",
    )
    .bind(session)
    .bind(fence.replica)
    .bind(fence.epoch)
    .execute(db)
    .await?;
    Ok(released.rows_affected() > 0)
}

/// Releases every session lease `replica` holds; says how many.
pub async fn release_all(db: &PgPool, replica: Uuid) -> sqlx::Result<u64> {
    let released = sqlx::query("update session_owners set replica_id = null where replica_id = $1")
        .bind(replica)
        .execute(db)
        .await?;
    Ok(released.rows_affected())
}

/// Hands session `session`'s lease to replica `to`, at the next epoch, as the replica of `fence` drains (ADR 38,
/// "Deploys"): only if `fence` is still the lease and `to` is alive, accepts links and isn't draining itself. The lease moves in one
/// transaction, so the session is never without an owner. It first waits, for up to 2 s (an error after), for a write
/// under `fence` that holds the lease ([`hold`]), and only then holds `to`'s row while it moves the lease, so `to`
/// starting to drain ([`replicas::drain`]) comes wholly before the move, which then refuses it, or after it, and `to`'s
/// heartbeat isn't held up by the wait. Returns the new epoch; `None` if `fence` is stale or `to` can't take it.
pub async fn hand_off(
    db: &PgPool,
    session: Uuid,
    fence: Fence,
    to: Uuid,
) -> sqlx::Result<Option<i64>> {
    let mut tx = db.begin().await?;
    // A write that holds the lease for long is left to finish: the session is kept, and its lease goes as this replica
    // deregisters, rather than holding up the hand-off of the others.
    sqlx::query("set local lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    let held: Option<i32> = sqlx::query_scalar(
        "select 1 from session_owners where session_id = $1 and replica_id = $2 and epoch = $3 for update",
    )
    .bind(session)
    .bind(fence.replica)
    .bind(fence.epoch)
    .fetch_optional(&mut *tx)
    .await?;
    if held.is_none() {
        return Ok(None);
    }
    let open: Option<i32> = sqlx::query_scalar(
        "select 1 from runtime_replicas
         where id = $1 and not draining and accepts_links and heartbeat_at > now() - make_interval(secs => $2)
         for share",
    )
    .bind(to)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(&mut *tx)
    .await?;
    if open.is_none() {
        return Ok(None);
    }
    let epoch = sqlx::query_scalar(
        "update session_owners set replica_id = $3, epoch = epoch + 1, claimed_at = now()
         where session_id = $1 and epoch = $2
         returning epoch",
    )
    .bind(session)
    .bind(fence.epoch)
    .bind(to)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(epoch)
}

/// The live replica other than `except`, not draining, accepting links and with an address, that owns the fewest sessions, and its
/// address: where a draining replica hands its next session (ADR 38, "Deploys"). `None` when there's none.
pub async fn fewest_owned(db: &PgPool, except: Uuid) -> sqlx::Result<Option<(Uuid, String)>> {
    sqlx::query_as(
        "select r.id, r.address from runtime_replicas r
         where r.id <> $1 and not r.draining and r.accepts_links and r.address is not null
           and r.heartbeat_at > now() - make_interval(secs => $2)
         order by (select count(*) from session_owners o where o.replica_id = r.id), r.started_at desc
         limit 1",
    )
    .bind(except)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// The live replica that owns session `session`, with the address it registered, where calls on the session are
/// forwarded (ADR 38); `None` when nobody does. A draining owner still owns its sessions until it hands them off.
pub async fn owner_at(db: &PgPool, session: Uuid) -> sqlx::Result<Option<(Uuid, Option<String>)>> {
    sqlx::query_as(
        "select o.replica_id, r.address from session_owners o join runtime_replicas r on r.id = o.replica_id
         where o.session_id = $1 and r.heartbeat_at > now() - make_interval(secs => $2)",
    )
    .bind(session)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// The sessions no live replica owns that need an owner (ADR 38): the active ones not deleted, whose pod is starting
/// or lost or whose link is down, and those with a queue, a question or a usage limit kept, which their owner carries
/// on. One that has been starting since after `starting_since` is left to the replica starting it, which claims it as
/// it records its first message.
pub async fn unowned(
    db: &PgPool,
    starting_since: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<Vec<crate::db::SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {} from sessions
         where ((phase not in ('stopped', 'parked') and deleted_at is null)
                or (limited_until is not null and phase <> 'stopped' and deleted_at is null)
                or exists (select 1 from session_queues q where q.session_id = sessions.id)
                or exists (select 1 from session_questions q where q.session_id = sessions.id))
           and not (phase = 'starting' and updated_at > $1)
           and not exists (select 1 from session_owners o join runtime_replicas r on r.id = o.replica_id
                           where o.session_id = sessions.id and r.heartbeat_at > now() - make_interval(secs => $2))
         order by created_at",
        crate::db::SESSION_COLUMNS
    )))
    .bind(starting_since)
    .bind(DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await
    .map(crate::db::readable_rows)
}

/// Who held session `session`'s lease last, alive or not: `None` if it has never been claimed, `Some(None)` once it
/// was released.
pub async fn holder(db: &PgPool, session: Uuid) -> sqlx::Result<Option<Option<Uuid>>> {
    sqlx::query_scalar("select replica_id from session_owners where session_id = $1")
        .bind(session)
        .fetch_optional(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sloppod_protocol::api::Phase;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        replicas::register(db, id, None).await.unwrap();
        replicas::accept_links(db, id).await.unwrap();
        id
    }

    async fn session(db: &PgPool) -> Uuid {
        crate::test_util::session(db, "dev").await
    }

    async fn kill(db: &PgPool, replica: Uuid) {
        sqlx::query("update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1")
            .bind(replica)
            .execute(db)
            .await
            .unwrap();
    }

    fn fence(replica: Uuid, epoch: i64) -> Fence {
        Fence { replica, epoch }
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_supervisor_is_sent_to_the_live_owner_elsewhere(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), replica(&db).await);
        replicas::register(&db, a, Some("10.0.0.5".parse().unwrap()))
            .await
            .unwrap();
        let s = session(&db).await;
        assert_eq!(owned_elsewhere(&db, s, b).await.unwrap(), None, "unowned");

        claim(&db, s, a).await.unwrap();
        assert_eq!(
            owned_elsewhere(&db, s, b).await.unwrap().as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(owned_elsewhere(&db, s, a).await.unwrap(), None, "its own");

        // One that's stopping takes no new links: the asker claims the session instead.
        replicas::drain(&db, a).await.unwrap();
        assert_eq!(owned_elsewhere(&db, s, b).await.unwrap(), None, "draining");

        sqlx::query("update runtime_replicas set draining = false where id = $1")
            .bind(a)
            .execute(&db)
            .await
            .unwrap();
        assert!(owned_elsewhere(&db, s, b).await.unwrap().is_some());
        kill(&db, a).await;
        assert_eq!(owned_elsewhere(&db, s, b).await.unwrap(), None, "dead");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_session_is_owned_by_one_live_replica_at_a_time(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        assert_eq!(owner(&db, s).await.unwrap(), None);

        assert_eq!(claim(&db, s, a).await.unwrap(), Some(1));
        assert_eq!(owner(&db, s).await.unwrap(), Some((a, 1)));
        assert_eq!(
            claim(&db, s, b).await.unwrap(),
            None,
            "a live replica holds it"
        );
        assert!(current(&db, s, fence(a, 1)).await.unwrap());

        // Claiming its own again moves the epoch on, so what it wrote under the earlier claim is stale.
        assert_eq!(claim(&db, s, a).await.unwrap(), Some(2));
        assert!(!current(&db, s, fence(a, 1)).await.unwrap());

        // Once its holder is dead, another claims it.
        kill(&db, a).await;
        assert_eq!(owner(&db, s).await.unwrap(), None);
        assert_eq!(claim(&db, s, b).await.unwrap(), Some(3));
        assert_eq!(owner(&db, s).await.unwrap(), Some((b, 3)));
        assert!(!current(&db, s, fence(a, 2)).await.unwrap());

        // A dead replica claims nothing.
        assert_eq!(claim(&db, session(&db).await, a).await.unwrap(), None);
        assert_eq!(take_over(&db, s, a).await.unwrap(), None);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_released_or_deregistered_lease_is_free_at_once(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        assert_eq!(claim(&db, s, a).await.unwrap(), Some(1));

        assert!(
            !release(&db, s, fence(a, 7)).await.unwrap(),
            "not its epoch"
        );
        assert!(
            !release(&db, s, fence(b, 1)).await.unwrap(),
            "not its lease"
        );
        assert!(release(&db, s, fence(a, 1)).await.unwrap());
        assert_eq!(owner(&db, s).await.unwrap(), None);
        assert_eq!(claim(&db, s, b).await.unwrap(), Some(2));

        replicas::deregister(&db, b).await.unwrap();
        assert_eq!(claim(&db, s, a).await.unwrap(), Some(3));

        let t = session(&db).await;
        assert_eq!(claim(&db, t, a).await.unwrap(), Some(1));
        assert_eq!(release_all(&db, a).await.unwrap(), 2);
        assert_eq!(owner(&db, t).await.unwrap(), None);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_take_over_claims_a_session_a_live_replica_holds(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        assert_eq!(take_over(&db, s, a).await.unwrap(), Some(1), "a free one");
        assert_eq!(take_over(&db, s, b).await.unwrap(), Some(2));
        assert_eq!(owner(&db, s).await.unwrap(), Some((b, 2)));
        assert!(!current(&db, s, fence(a, 1)).await.unwrap());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_back_from_the_dead_holds_no_session_leases(db: PgPool) {
        let a = replica(&db).await;
        let s = session(&db).await;
        assert_eq!(claim(&db, s, a).await.unwrap(), Some(1));
        assert!(replicas::heartbeat(&db, a).await.unwrap());
        assert!(
            current(&db, s, fence(a, 1)).await.unwrap(),
            "a heartbeat in time keeps it"
        );
        kill(&db, a).await;
        assert!(replicas::heartbeat(&db, a).await.unwrap());
        assert!(!current(&db, s, fence(a, 1)).await.unwrap());
        assert_eq!(claim(&db, s, a).await.unwrap(), Some(2));
        replicas::register(&db, a, None).await.unwrap();
        assert!(
            !current(&db, s, fence(a, 2)).await.unwrap(),
            "nor one registered again"
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn writes_under_a_stale_lease_do_nothing(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        let old = fence(a, claim(&db, s, a).await.unwrap().unwrap());

        let written =
            crate::db::append_event_fenced(&db, s, &json!({"sessionUpdate": "x"}), Some(old))
                .await
                .unwrap();
        assert!(matches!(written, Fenced::Written((1, _))));
        assert!(matches!(
            crate::db::set_phase_fenced(&db, s, Phase::Working, Some(old))
                .await
                .unwrap(),
            Fenced::Written(Some(_))
        ));
        assert_eq!(
            crate::db::save_queue_fenced(&db, s, &[json!({"blocks": []})], Some(old))
                .await
                .unwrap(),
            Fenced::Written(())
        );

        let new = fence(b, take_over(&db, s, b).await.unwrap().unwrap());
        assert_eq!(
            crate::db::append_event_fenced(&db, s, &json!({"sessionUpdate": "y"}), Some(old))
                .await
                .unwrap(),
            Fenced::Stale
        );
        assert!(matches!(
            crate::db::set_phase_fenced(&db, s, Phase::Idle, Some(old))
                .await
                .unwrap(),
            Fenced::Stale
        ));
        assert_eq!(
            crate::db::save_queue_fenced(&db, s, &[], Some(old))
                .await
                .unwrap(),
            Fenced::Stale
        );
        assert_eq!(crate::db::last_event(&db, s).await.unwrap(), 1);
        let row = crate::db::get_session(&db, s).await.unwrap().unwrap();
        assert_eq!(row.phase(), Phase::Working);
        assert_eq!(crate::db::queues(&db).await.unwrap().len(), 1);

        // The new owner's go through, and so do writes with no fence (a hub with no replica, in tests).
        assert!(matches!(
            crate::db::append_event_fenced(&db, s, &json!({"sessionUpdate": "y"}), Some(new))
                .await
                .unwrap(),
            Fenced::Written((2, _))
        ));
        assert!(matches!(
            crate::db::set_phase_fenced(&db, s, Phase::Idle, None)
                .await
                .unwrap(),
            Fenced::Written(Some(_))
        ));
        assert_eq!(
            crate::db::save_queue_fenced(&db, s, &[], Some(new))
                .await
                .unwrap(),
            Fenced::Written(())
        );
        assert!(crate::db::queues(&db).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_claim_waits_for_a_write_under_the_lease_it_takes(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        let old = fence(a, claim(&db, s, a).await.unwrap().unwrap());
        // `a` is mid-write, holding its lease.
        let mut tx = db.begin().await.unwrap();
        assert!(hold(&mut tx, s, old).await.unwrap());
        let taking = tokio::spawn({
            let db = db.clone();
            async move { take_over(&db, s, b).await.unwrap() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!taking.is_finished(), "the claim waits for the write");
        crate::db::save_queue(&mut *tx, s, &[json!({"blocks": []})])
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(taking.await.unwrap(), Some(2));

        // And a write that comes after the claim finds its lease stale, though it started reading before.
        let mut tx = db.begin().await.unwrap();
        assert!(!hold(&mut tx, s, old).await.unwrap());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn the_sessions_nobody_owns_that_need_an_owner_are_found(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let phase = |s: Uuid, phase: Phase| {
            let db = db.clone();
            async move {
                crate::db::set_phase(&db, s, phase).await.unwrap();
            }
        };
        let idle = session(&db).await;
        phase(idle, Phase::Idle).await;
        let parked = session(&db).await;
        phase(parked, Phase::Parked).await;
        let queued = session(&db).await;
        phase(queued, Phase::Parked).await;
        crate::db::save_queue(&db, queued, &[json!({"blocks": []})])
            .await
            .unwrap();
        let asking = session(&db).await;
        phase(asking, Phase::Parked).await;
        crate::db::save_question(&db, asking, Uuid::now_v7(), &json!([]))
            .await
            .unwrap();
        let limited = session(&db).await;
        phase(limited, Phase::Parked).await;
        crate::db::set_limited_until(&db, limited, Some(chrono::Utc::now()))
            .await
            .unwrap();
        let starting = session(&db).await;
        let stopped = session(&db).await;
        phase(stopped, Phase::Stopped).await;

        let found = |since: chrono::DateTime<chrono::Utc>| {
            let db = db.clone();
            async move {
                let mut ids: Vec<Uuid> = unowned(&db, since)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|s| s.id)
                    .collect();
                ids.sort();
                ids
            }
        };
        let sorted = |mut ids: Vec<Uuid>| {
            ids.sort();
            ids
        };
        let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
        // One that started just now is its starter's to claim; one starting for long is anyone's.
        assert_eq!(
            found(hour_ago).await,
            sorted(vec![idle, queued, asking, limited])
        );
        assert_eq!(
            found(chrono::Utc::now() + chrono::Duration::seconds(1)).await,
            sorted(vec![idle, queued, asking, limited, starting])
        );

        // Owned by a live replica, it's not for the sweep; once its owner is dead or let it go, it is again.
        claim(&db, idle, a).await.unwrap();
        let held = fence(b, claim(&db, queued, b).await.unwrap().unwrap());
        assert_eq!(found(hour_ago).await, sorted(vec![asking, limited]));
        kill(&db, a).await;
        assert!(release(&db, queued, held).await.unwrap());
        assert_eq!(
            found(hour_ago).await,
            sorted(vec![idle, queued, asking, limited])
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_draining_replica_hands_its_sessions_to_the_live_one_with_fewest(db: PgPool) {
        let ip = |n: u8| Some(std::net::IpAddr::from([10, 0, 0, n]));
        let (a, b, c) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        for (id, n) in [(a, 1), (b, 2), (c, 3)] {
            replicas::register(&db, id, ip(n)).await.unwrap();
            replicas::accept_links(&db, id).await.unwrap();
        }
        // One with no address can't be linked to.
        replica(&db).await;
        let (s, t, u) = (session(&db).await, session(&db).await, session(&db).await);
        let held = fence(a, claim(&db, s, a).await.unwrap().unwrap());
        let on_t = fence(a, claim(&db, t, a).await.unwrap().unwrap());
        claim(&db, u, b).await.unwrap();

        assert_eq!(
            fewest_owned(&db, a).await.unwrap(),
            Some((c, "10.0.0.3".into()))
        );
        assert!(!draining_elsewhere(&db, s, c).await.unwrap());
        replicas::drain(&db, a).await.unwrap();
        // A supervisor sent to `c` waits for the lease there, but `a` doesn't wait for itself.
        assert!(draining_elsewhere(&db, s, c).await.unwrap());
        assert!(!draining_elsewhere(&db, s, a).await.unwrap());
        assert_eq!(
            hand_off(&db, s, held, c).await.unwrap(),
            Some(held.epoch + 1)
        );
        assert_eq!(owner(&db, s).await.unwrap(), Some((c, held.epoch + 1)));
        assert!(!draining_elsewhere(&db, s, c).await.unwrap());
        assert!(!current(&db, s, held).await.unwrap());
        assert_eq!(
            hand_off(&db, s, held, b).await.unwrap(),
            None,
            "not its lease any more"
        );
        // `b` and `c` own one each now: either will do, but not a draining or dead one.
        assert!(matches!(fewest_owned(&db, a).await.unwrap(), Some((r, _)) if r == b || r == c));
        replicas::drain(&db, c).await.unwrap();
        kill(&db, b).await;
        assert_eq!(fewest_owned(&db, a).await.unwrap(), None);
        assert_eq!(hand_off(&db, t, on_t, c).await.unwrap(), None, "draining");
        assert_eq!(hand_off(&db, t, on_t, b).await.unwrap(), None, "dead");
        assert_eq!(owner(&db, t).await.unwrap(), Some((a, on_t.epoch)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_is_a_target_only_while_it_accepts_links(db: PgPool) {
        let ip = |n: u8| Some(std::net::IpAddr::from([10, 0, 0, n]));
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        replicas::register(&db, a, ip(1)).await.unwrap();
        replicas::register(&db, b, ip(2)).await.unwrap();
        let s = session(&db).await;
        let held = fence(a, claim(&db, s, a).await.unwrap().unwrap());

        // `b` has registered and heartbeats, but hasn't bound the listener supervisors link to yet.
        assert_eq!(fewest_owned(&db, a).await.unwrap(), None);
        assert_eq!(hand_off(&db, s, held, b).await.unwrap(), None);
        assert!(replicas::accept_links(&db, b).await.unwrap());
        assert_eq!(
            fewest_owned(&db, a).await.unwrap(),
            Some((b, "10.0.0.2".into()))
        );

        // `b`'s row is forgotten and written again, as its heartbeat comes back: no target until it accepts links
        // again, which it doesn't once it drains, whichever of the two the database takes first.
        replicas::register(&db, b, ip(2)).await.unwrap();
        assert_eq!(fewest_owned(&db, a).await.unwrap(), None);
        assert_eq!(hand_off(&db, s, held, b).await.unwrap(), None);
        replicas::drain(&db, b).await.unwrap();
        assert!(!replicas::accept_links(&db, b).await.unwrap());
        assert_eq!(fewest_owned(&db, a).await.unwrap(), None);

        let c = Uuid::now_v7();
        replicas::register(&db, c, ip(3)).await.unwrap();
        assert!(replicas::accept_links(&db, c).await.unwrap());
        replicas::drain(&db, c).await.unwrap();
        assert_eq!(fewest_owned(&db, a).await.unwrap(), None);
        assert_eq!(hand_off(&db, s, held, c).await.unwrap(), None);
        assert_eq!(owner(&db, s).await.unwrap(), Some((a, held.epoch)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_live_owner_with_no_address_is_one_a_supervisor_cant_be_sent_to(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        claim(&db, s, a).await.unwrap().unwrap();
        assert!(owned_unaddressed(&db, s, b).await.unwrap());
        assert!(!owned_unaddressed(&db, s, a).await.unwrap(), "not its own");
        // A draining one is waited for instead, and not taken over.
        replicas::drain(&db, a).await.unwrap();
        assert!(!owned_unaddressed(&db, s, b).await.unwrap());
        assert!(draining_elsewhere(&db, s, b).await.unwrap());
        assert_eq!(take_over_unaddressed(&db, s, b).await.unwrap(), None);
        assert_eq!(owner(&db, s).await.unwrap().map(|(r, _)| r), Some(a));
        // Nor is one with an address; one without, not draining, is.
        let t = session(&db).await;
        let addressed = Uuid::now_v7();
        replicas::register(&db, addressed, Some(std::net::IpAddr::from([10, 0, 0, 9])))
            .await
            .unwrap();
        claim(&db, t, addressed).await.unwrap().unwrap();
        assert_eq!(take_over_unaddressed(&db, t, b).await.unwrap(), None);
        let c = replica(&db).await;
        let u = session(&db).await;
        claim(&db, u, c).await.unwrap().unwrap();
        assert!(take_over_unaddressed(&db, u, b).await.unwrap().is_some());
        assert_eq!(owner(&db, u).await.unwrap().map(|(r, _)| r), Some(b));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_takeover_waiting_on_a_write_sees_its_holder_start_draining(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        let held = fence(a, claim(&db, s, a).await.unwrap().unwrap());
        // `a` is mid-write, holding its lease, as `b` starts to take the session over from it.
        let mut write = db.begin().await.unwrap();
        assert!(hold(&mut write, s, held).await.unwrap());
        let taking = tokio::spawn({
            let db = db.clone();
            async move { take_over_unaddressed(&db, s, b).await.unwrap() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        // `a` starts to drain meanwhile, then its write ends.
        replicas::drain(&db, a).await.unwrap();
        write.commit().await.unwrap();
        assert_eq!(
            taking.await.unwrap(),
            None,
            "a draining holder isn't taken over"
        );
        assert_eq!(owner(&db, s).await.unwrap(), Some((a, held.epoch)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_hand_off_waiting_on_a_write_holds_up_nothing_of_its_target(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        let held = fence(a, claim(&db, s, a).await.unwrap().unwrap());
        // `a` is mid-write, holding its lease, as the hand-off to `b` starts.
        let mut write = db.begin().await.unwrap();
        assert!(hold(&mut write, s, held).await.unwrap());
        let handing = tokio::spawn({
            let db = db.clone();
            async move { hand_off(&db, s, held, b).await.unwrap() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!handing.is_finished(), "the hand-off waits for the write");
        // Meanwhile `b` keeps its heartbeat, and may start to drain itself.
        let target = std::time::Duration::from_secs(2);
        assert!(
            tokio::time::timeout(target, replicas::heartbeat(&db, b))
                .await
                .expect("the heartbeat isn't held up")
                .unwrap()
        );
        tokio::time::timeout(target, replicas::drain(&db, b))
            .await
            .expect("nor is draining")
            .unwrap();
        write.commit().await.unwrap();
        // It's then refused: the lease stays with `a`, which hands it elsewhere.
        assert_eq!(handing.await.unwrap(), None);
        assert_eq!(owner(&db, s).await.unwrap(), Some((a, held.epoch)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_lease_is_reclaimed_only_if_nobody_claimed_it_since(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let s = session(&db).await;
        let held = fence(a, claim(&db, s, a).await.unwrap().unwrap());
        // Still held, or dropped as its heartbeat came back late: reclaimed at the next epoch.
        assert_eq!(reclaim(&db, s, held).await.unwrap(), Some(2));
        kill(&db, a).await;
        assert!(replicas::heartbeat(&db, a).await.unwrap());
        assert_eq!(owner(&db, s).await.unwrap(), None);
        assert_eq!(reclaim(&db, s, fence(a, 2)).await.unwrap(), Some(3));
        // Claimed by another since: not reclaimed.
        assert_eq!(take_over(&db, s, b).await.unwrap(), Some(4));
        assert_eq!(reclaim(&db, s, fence(a, 3)).await.unwrap(), None);
        assert_eq!(owner(&db, s).await.unwrap(), Some((b, 4)));
    }
}
