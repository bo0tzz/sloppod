//! The "Open in …" handlers an owner adds in Settings (ADR 34, 2026-12-23), beside the runtime's built-in ones.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Handler {
    pub id: Uuid,
    pub owner: String,
    pub name: String,
    /// File extensions, lowercase without the dot, or media types (`model/3mf`, `image/*`).
    pub accepts: Vec<String>,
    /// A URL with `{url}` where the file's link goes, URL-encoded.
    pub template: String,
    pub hint: Option<String>,
    /// How many GETs its link answers: the requests the app makes for one opening.
    pub views: i32,
    pub created_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, owner, name, accepts, template, hint, views, created_at";

pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Handler>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from open_handlers where owner = $1 order by created_at, id"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn get(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Handler>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from open_handlers where owner = $1 and id = $2"
    )))
    .bind(owner)
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn add(db: &PgPool, handler: &Handler) -> sqlx::Result<()> {
    sqlx::query(
        "insert into open_handlers (id, owner, name, accepts, template, hint, views, created_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(handler.id)
    .bind(&handler.owner)
    .bind(&handler.name)
    .bind(&handler.accepts)
    .bind(&handler.template)
    .bind(&handler.hint)
    .bind(handler.views)
    .bind(handler.created_at)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether it removed one.
pub async fn remove(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<bool> {
    let done = sqlx::query("delete from open_handlers where owner = $1 and id = $2")
        .bind(owner)
        .bind(id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}
