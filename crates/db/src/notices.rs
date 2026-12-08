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

    /// The notice's stable id: its producer's kind and row, the same under every claim.
    pub fn notice_id(&self) -> String {
        match self.producer {
            Producer::Wait { id, .. } => wait_notice(id),
        }
    }
}

/// The notice id of wait `id`'s notice.
pub fn wait_notice(id: Uuid) -> String {
    format!("wait:{id}")
}

/// Keeps `queue` as session `session`'s queue if the notice `receipt` is for may still go: its producer still has the
/// claim it was produced under and isn't finished, and the session's queue hasn't taken it under another. Says whether
/// it was kept; `false` leaves everything as it was, and the notice is to be dropped.
pub async fn save_queue_once(
    db: &PgPool,
    session: Uuid,
    queue: &[Value],
    receipt: &Receipt,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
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
    };
    if !current {
        return Ok(false);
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
        return Ok(false);
    }
    crate::db::save_queue(&mut *tx, session, queue).await?;
    tx.commit().await?;
    Ok(true)
}
