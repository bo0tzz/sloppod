//! The records of files and ports sessions show the user (ADR 34): one per session and path (or port) while it isn't
//! retracted. A file's copies are the runtime's `shown`, in the blob store.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ShownFile {
    pub id: Uuid,
    pub session_id: Uuid,
    /// Relative to the workspace root.
    pub path: String,
    pub title: Option<String>,
    pub size: i64,
    /// Nanoseconds since the epoch.
    pub mtime: i64,
    pub content_type: String,
    pub read_at: DateTime<Utc>,
    pub kept: bool,
    pub opened_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub retracted_at: Option<DateTime<Utc>>,
    pub retraction_reason: Option<String>,
    /// When a read last found the file gone from its running pod, so its copy was served; cleared by one that finds it.
    pub gone_at: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "id, session_id, path, title, size, mtime, content_type, read_at, kept, opened_at, created_at, \
    retracted_at, retraction_reason, gone_at";

/// What a read found of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub size: i64,
    pub mtime: i64,
    pub content_type: String,
    pub kept: bool,
}

/// The session's record of `path` that isn't retracted.
pub async fn current(db: &PgPool, session: Uuid, path: &str) -> sqlx::Result<Option<ShownFile>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from shown_files where session_id = $1 and path = $2 and retracted_at is null"
    )))
    .bind(session)
    .bind(path)
    .fetch_optional(db)
    .await
}

/// One of the session's records, retracted or not.
pub async fn get(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<ShownFile>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from shown_files where session_id = $1 and id = $2"
    )))
    .bind(session)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// The session's records, oldest first.
pub async fn list(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<ShownFile>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from shown_files where session_id = $1 order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// Records the session showing `path` as just read, under the record it has (whose title a new one replaces), or a new
/// one with `id`; the record as it is now.
pub async fn shown(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    path: &str,
    title: Option<&str>,
    read: &Read,
) -> sqlx::Result<ShownFile> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into shown_files (id, session_id, path, title, size, mtime, content_type, read_at, kept) \
         values ($1, $2, $3, $4, $5, $6, $7, now(), $8) \
         on conflict (session_id, path) where retracted_at is null do update set \
           title = coalesce(excluded.title, shown_files.title), size = excluded.size, mtime = excluded.mtime, \
           content_type = excluded.content_type, read_at = now(), kept = excluded.kept, opened_at = now(), \
           gone_at = null \
         returning {COLUMNS}"
    )))
    .bind(id)
    .bind(session)
    .bind(path)
    .bind(title)
    .bind(read.size)
    .bind(read.mtime)
    .bind(&read.content_type)
    .bind(read.kept)
    .fetch_one(db)
    .await
}

/// Records a read of a record that isn't retracted: what it found, or with `None` that it was unchanged. Says whether
/// the record was still there to take it.
pub async fn read(db: &PgPool, id: Uuid, read: Option<&Read>) -> sqlx::Result<bool> {
    let query = match read {
        Some(read) => sqlx::query(
            "update shown_files set size = $2, mtime = $3, content_type = $4, kept = $5, read_at = now(), \
             opened_at = now(), gone_at = null where id = $1 and retracted_at is null",
        )
        .bind(id)
        .bind(read.size)
        .bind(read.mtime)
        .bind(&read.content_type)
        .bind(read.kept),
        None => sqlx::query(
            "update shown_files set read_at = now(), opened_at = now(), gone_at = null where id = $1 \
             and retracted_at is null",
        )
        .bind(id),
    };
    Ok(query.execute(db).await?.rows_affected() > 0)
}

/// Marks a record's copy as opened (served from the store while its pod is down), and with `gone` that it was served
/// because the running pod found the file gone.
pub async fn opened(db: &PgPool, id: Uuid, gone: bool) -> sqlx::Result<()> {
    sqlx::query(
        "update shown_files set opened_at = now(), \
         gone_at = case when $2 then coalesce(gone_at, now()) else gone_at end where id = $1",
    )
    .bind(id)
    .bind(gone)
    .execute(db)
    .await
    .map(|_| ())
}

/// Records that a record's copy is gone.
pub async fn unkept(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update shown_files set kept = false where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// Retracts one of the session's records, with the reason: whether it did (`false` for one retracted already), or
/// `None` when the session has no such record.
pub async fn retract(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    reason: &str,
) -> sqlx::Result<Option<bool>> {
    let retracted = sqlx::query(
        "update shown_files set retracted_at = now(), retraction_reason = $3, kept = false \
         where session_id = $1 and id = $2 and retracted_at is null",
    )
    .bind(session)
    .bind(id)
    .bind(reason)
    .execute(db)
    .await?;
    if retracted.rows_affected() > 0 {
        return Ok(Some(true));
    }
    Ok(get(db, session, id).await?.map(|_| false))
}

/// The session's kept copies as `(id, size)`, the most recently opened first.
pub async fn kept(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<(Uuid, i64)>> {
    sqlx::query_as(
        "select id, size from shown_files where session_id = $1 and kept and retracted_at is null \
         order by opened_at desc, id",
    )
    .bind(session)
    .fetch_all(db)
    .await
}

/// Which of `ids` have a record that isn't retracted, for the sweep of copies whose record has gone.
pub async fn held(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("select id from shown_files where id = any($1) and retracted_at is null")
        .bind(ids)
        .fetch_all(db)
        .await
}

/// Deletes the session's records, as it's purged.
pub async fn delete_session(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from shown_files where session_id = $1")
        .bind(session)
        .execute(db)
        .await?;
    sqlx::query("delete from shown_ports where session_id = $1")
        .bind(session)
        .execute(db)
        .await
        .map(|_| ())
}

/// A port a session showed the user: opened on the preview domain, not read or kept.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ShownPort {
    pub id: Uuid,
    pub session_id: Uuid,
    pub port: i32,
    pub title: Option<String>,
    pub created_at: DateTime<Utc>,
    pub retracted_at: Option<DateTime<Utc>>,
    pub retraction_reason: Option<String>,
}

const PORT_COLUMNS: &str =
    "id, session_id, port, title, created_at, retracted_at, retraction_reason";

/// Records the session showing `port`, under the record it has (whose title a new one replaces), or a new one.
pub async fn show_port(
    db: &PgPool,
    session: Uuid,
    port: u16,
    title: Option<&str>,
) -> sqlx::Result<ShownPort> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into shown_ports (id, session_id, port, title) values ($1, $2, $3, $4) \
         on conflict (session_id, port) where retracted_at is null do update set \
           title = coalesce(excluded.title, shown_ports.title) \
         returning {PORT_COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(session)
    .bind(i32::from(port))
    .bind(title)
    .fetch_one(db)
    .await
}

/// The session's shown ports, oldest first, retracted ones included.
pub async fn list_ports(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<ShownPort>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {PORT_COLUMNS} from shown_ports where session_id = $1 order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// Retracts one of the session's shown ports, as [`retract`] does a file.
pub async fn retract_port(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    reason: &str,
) -> sqlx::Result<Option<bool>> {
    let retracted = sqlx::query(
        "update shown_ports set retracted_at = now(), retraction_reason = $3 \
         where session_id = $1 and id = $2 and retracted_at is null",
    )
    .bind(session)
    .bind(id)
    .bind(reason)
    .execute(db)
    .await?;
    if retracted.rows_affected() > 0 {
        return Ok(Some(true));
    }
    let exists: bool = sqlx::query_scalar(
        "select exists (select 1 from shown_ports where session_id = $1 and id = $2)",
    )
    .bind(session)
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(exists.then_some(false))
}
