//! Notices to sessions delivered once (ADR 38, "Effects inside sloppod"). A notice a claimed row produces carries a
//! [`Receipt`]: its stable id and the claim it was produced under. Queueing it is one transaction that checks the
//! producer still has that claim and isn't finished, takes the receipt, and keeps the session's queue; a copy that fails
//! either check is dropped.

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// The row a notice comes from, with the claim it was produced under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Producer {
    /// A wait that fired (`session_waits`).
    Wait { id: Uuid, claim: i64 },
    /// A row claimed in `row_claims` (`claims`), under its claim's number, which no other claim has: `notice` names
    /// what it tells, the same under every claim, e.g. a watched pull request's change from what was seen before.
    Claimed {
        kind: &'static str,
        claim: i64,
        notice: u64,
    },
}

/// What a notice that must land once carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receipt {
    pub producer: Producer,
}

impl Receipt {
    pub fn wait(id: Uuid, claim: i64) -> Self {
        Self {
            producer: Producer::Wait { id, claim },
        }
    }

    /// A notice from a row claimed under `kind` with claim `claim`; `notice` names what it tells, stably (e.g. with
    /// [`fingerprint`]).
    pub fn claimed(kind: &'static str, claim: i64, notice: u64) -> Self {
        Self {
            producer: Producer::Claimed {
                kind,
                claim,
                notice,
            },
        }
    }

    /// The notice's stable id: its producer's kind and row, the same under every claim.
    pub fn notice_id(&self) -> String {
        match self.producer {
            Producer::Wait { id, .. } => wait_notice(id),
            Producer::Claimed { kind, notice, .. } => format!("{kind}:{notice:016x}"),
        }
    }
}

/// A stable fingerprint of `parts`, the same on every replica and build (FNV-1a), for a notice's id.
pub fn fingerprint(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// The notice id of wait `id`'s notice.
pub fn wait_notice(id: Uuid) -> String {
    format!("wait:{id}")
}

/// What became of a notice that must land once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    /// Queued, with its receipt.
    Kept,
    /// The session's queue took it before, under this claim or an earlier one: this copy is dropped.
    Duplicate,
    /// Its producer has a newer claim, or is finished: this copy is dropped.
    Stale,
}

/// Keeps `queue` as session `session`'s queue if the notice `receipt` is for may still go: its producer still has the
/// claim it was produced under and isn't finished, and the session's queue hasn't taken it under another. Anything
/// but [`Saved::Kept`] leaves everything as it was, and the notice is to be dropped. Written by the session's owner
/// under the lease `fence` (ADR 38), it keeps nothing if that isn't current, and the notice isn't dropped: its
/// producer tries again, and the session's new owner takes it.
pub async fn save_queue_once(
    db: &PgPool,
    session: Uuid,
    queue: &[Value],
    receipt: &Receipt,
    fence: Option<crate::owners::Fence>,
) -> sqlx::Result<crate::owners::Fenced<Saved>> {
    use crate::owners::Fenced;
    let mut tx = db.begin().await?;
    if let Some(fence) = fence
        && !crate::owners::hold(&mut tx, session, fence).await?
    {
        return Ok(Fenced::Stale);
    }
    let current = match receipt.producer {
        Producer::Wait { id, claim } => sqlx::query_scalar::<_, i32>(
            "select 1 from session_waits where id = $1 and session_id = $2 and claim = $3 \
               and notice is not null and notified_at is null for update",
        )
        .bind(id)
        .bind(session)
        .bind(claim)
        .fetch_optional(&mut *tx)
        .await?
        .is_some(),
        Producer::Claimed { kind, claim, .. } => sqlx::query_scalar::<_, i32>(
            "select 1 from row_claims where kind = $1 and claim = $2 for update",
        )
        .bind(kind)
        .bind(claim)
        .fetch_optional(&mut *tx)
        .await?
        .is_some(),
    };
    if !current {
        return Ok(Fenced::Written(Saved::Stale));
    }
    let taken = sqlx::query(
        "insert into notice_receipts (session_id, notice_id) values ($1, $2) on conflict do nothing",
    )
    .bind(session)
    .bind(receipt.notice_id())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if !taken {
        return Ok(Fenced::Written(Saved::Duplicate));
    }
    crate::db::save_queue(&mut *tx, session, queue).await?;
    tx.commit().await?;
    Ok(Fenced::Written(Saved::Kept))
}

/// Whether session `session`'s log has the notice `notice_id`, as the hub records one that must land once.
pub async fn logged(db: &PgPool, session: Uuid, notice_id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from session_events where session_id = $1 \
           and payload->'_meta'->'sloppod'->>'noticeId' = $2)",
    )
    .bind(session)
    .bind(notice_id)
    .fetch_one(db)
    .await
}
