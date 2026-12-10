//! The records of files uploaded to a session (ADR 17, `docs/api.md`): who uploaded each, for which session, the name
//! it was sent with and where it goes in the pod. Their content is in the blob store (`BlobKey::upload`, ADR 34) until
//! the session's supervisor has written them; the runtime's `uploads` keeps it there and the session hub delivers it.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

/// A file's record as it's uploaded.
pub struct NewUpload<'a> {
    pub id: Uuid,
    pub owner: &'a str,
    /// `None` for a file waiting for the first message of a session not started yet.
    pub session: Option<Uuid>,
    pub name: &'a str,
    pub file_name: &'a str,
    pub path: &'a str,
    pub mime_type: &'a str,
    pub size: u64,
}

pub async fn insert(db: &PgPool, new: &NewUpload<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "insert into uploads (id, owner, session_id, name, file_name, path, mime_type, size) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(new.id)
    .bind(new.owner)
    .bind(new.session)
    .bind(new.name)
    .bind(new.file_name)
    .bind(new.path)
    .bind(new.mime_type)
    .bind(new.size as i64)
    .execute(db)
    .await
    .map(|_| ())
}

/// Forgets a record whose content couldn't be kept.
pub async fn delete(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from uploads where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// The names in the uploads directory the owner's files for `session` (or waiting for a new one) have already.
pub async fn taken_names(
    db: &PgPool,
    owner: &str,
    session: Option<Uuid>,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "select file_name from uploads where owner = $1 and session_id is not distinct from $2",
    )
    .bind(owner)
    .bind(session)
    .fetch_all(db)
    .await
}

/// The id of the upload a prompt block links to, if it does.
pub fn linked(block: &Value) -> Option<Uuid> {
    if block["type"] != "resource_link" {
        return None;
    }
    block["_meta"]["sloppod"]["upload"].as_str()?.parse().ok()
}

/// The `resource_link` block a prompt carries for an upload: its path in the pod, name, type and size, and its id,
/// for the runtime to write it there before the agent reads the prompt.
fn link_block(id: Uuid, (name, path, mime_type, size): (String, String, String, i64)) -> Value {
    json!({
        "type": "resource_link",
        "uri": format!("file://{path}"),
        "name": name,
        "mimeType": mime_type,
        "size": size,
        "_meta": {"sloppod": {"upload": id}},
    })
}

/// The block linking the owner's file uploaded to `session`, noting that a prompt refers to it so it isn't swept;
/// `None` when it isn't one.
pub async fn reference(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<Value>> {
    let row: Option<(String, String, String, i64)> = sqlx::query_as(
        "update uploads set referenced_at = now() \
         where id = $1 and owner = $2 and session_id = $3 returning name, path, mime_type, size",
    )
    .bind(id)
    .bind(owner)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| link_block(id, row)))
}

/// The block linking the owner's file waiting for a new session; `None` when it isn't one.
pub async fn waiting(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Value>> {
    let row: Option<(String, String, String, i64)> = sqlx::query_as(
        "select name, path, mime_type, size from uploads \
         where id = $1 and owner = $2 and session_id is null",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| link_block(id, row)))
}

/// Makes files uploaded for a new session that session's, referred to by its first message, all or none. Whether it
/// had them all: one may be another session's already, or swept, since it was checked; then the rest stay waiting.
pub async fn attach(db: &PgPool, owner: &str, session: Uuid, ids: &[Uuid]) -> sqlx::Result<bool> {
    let mut unique = ids.to_vec();
    unique.sort();
    unique.dedup();
    let mut tx = db.begin().await?;
    let done = sqlx::query(
        "update uploads set session_id = $3, referenced_at = now() \
         where id = any($1) and owner = $2 and session_id is null",
    )
    .bind(&unique)
    .bind(owner)
    .bind(session)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() != unique.len() as u64 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// Gives back the files a new session claimed ([`attach`]) when it isn't started after all, for the user's retry.
pub async fn detach(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("update uploads set session_id = null where session_id = $1 and written_at is null")
        .bind(session)
        .execute(db)
        .await
        .map(|_| ())
}

/// An upload a prompt links to, as delivery needs it: its name in the uploads directory, where it is (or will be),
/// and whether the supervisor has written it there.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub file_name: String,
    pub path: String,
    pub written: bool,
}

pub async fn stored(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<Stored>> {
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "select file_name, path, written_at is not null from uploads where id = $1 and session_id = $2",
    )
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(file_name, path, written)| Stored {
        file_name,
        path,
        written,
    }))
}

/// The supervisor wrote the file to `path`.
pub async fn written(db: &PgPool, id: Uuid, path: &str) -> sqlx::Result<()> {
    sqlx::query("update uploads set path = $2, written_at = now() where id = $1")
        .bind(id)
        .bind(path)
        .execute(db)
        .await
        .map(|_| ())
}

/// Forgets files still to be written that nothing waits to deliver: no prompt referred to them within a day of their
/// upload, or the prompts that did, a day or more ago, are neither in their session's kept queue nor its first message
/// any more (refused, taken back out of the queue). And every file of a purged session, whose row stays (so no
/// cascade). Their ids, for their content to go too.
pub async fn sweep_unreferenced(db: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "delete from uploads u where exists (select 1 from sessions s where s.id = u.session_id \
                                             and s.purged_at is not null) \
         or u.written_at is null and ( \
           (u.referenced_at is null and u.created_at < now() - interval '1 day') \
           or (u.referenced_at < now() - interval '1 day' \
             and not exists (select 1 from session_queues q where q.session_id = u.session_id \
                             and strpos(q.messages::text, u.id::text) > 0) \
             and not exists (select 1 from sessions s where s.id = u.session_id \
                             and strpos(coalesce(s.pending_images::text, ''), u.id::text) > 0))) \
         returning u.id",
    )
    .fetch_all(db)
    .await
}

/// Which of `ids` are files still to be written to their pod, whose content is still needed.
pub async fn unwritten(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("select id from uploads where id = any($1) and written_at is null")
        .bind(ids)
        .fetch_all(db)
        .await
}
