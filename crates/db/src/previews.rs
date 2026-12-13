//! What sessions' lifecycle needs of the logins on preview hosts (ADR 34): whether one still holds. The preview
//! origin itself is the runtime's `previews`.

use sqlx::PgPool;
use uuid::Uuid;

/// A login on a preview host: whose, for which session and host, and the UI that may frame it.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize, serde::Deserialize)]
pub struct Login {
    /// The SHA-256 of its cookie's value, hex.
    pub id_hash: String,
    pub owner: String,
    pub session_id: Uuid,
    pub host: String,
    pub ui_origin: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Whether a login still holds: unexpired, not ended, and its session still its owner's, not deleted or archived.
pub async fn holds(db: &PgPool, login: &Login) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from preview_logins l join sessions s on s.id = l.session_id \
         where l.id_hash = $1 and l.expires_at > now() and s.owner = l.owner \
         and s.deleted_at is null and s.archived_at is null)",
    )
    .bind(&login.id_hash)
    .fetch_one(db)
    .await
}
