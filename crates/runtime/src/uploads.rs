//! Files uploaded to a session (ADR 17, `docs/api.md`). The runtime keeps a file until the session's supervisor has
//! written it to the uploads directory in the pod, which it's sent just before the prompt linking to it reaches the
//! agent, and a prompt links to it with a `resource_link` block naming its id. Only that link, never the file's
//! content, goes into the session's log.

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Value, json};
use sloppod_protocol::api::Upload;
use sloppod_protocol::link::{UPLOADS_DIR, upload_file_name};
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::users::User;

/// The largest file a session takes.
pub const MAX_BYTES: usize = 25 << 20;
/// The most files one message links to.
pub const MAX_PER_MESSAGE: usize = 10;
/// The longest name a file is shown with, in characters.
const MAX_SHOWN_NAME: usize = 200;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/uploads", post(upload_for_new_session))
        .route("/sessions/{id}/uploads", post(upload_to_session))
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("not found")]
    NotFound,
    #[error("a file can be at most {} MB", MAX_BYTES >> 20)]
    TooBig,
    #[error("a message links to at most {MAX_PER_MESSAGE} files")]
    TooMany,
    #[error("{0} isn't a file uploaded to this session")]
    Unknown(Uuid),
    #[error(transparent)]
    Failed(#[from] sqlx::Error),
}

impl UploadError {
    pub fn into_api(self) -> ApiError {
        match self {
            UploadError::NotFound => not_found(),
            UploadError::TooBig => ApiError(StatusCode::PAYLOAD_TOO_LARGE, self.to_string()),
            UploadError::TooMany | UploadError::Unknown(_) => bad_request(self.to_string()),
            UploadError::Failed(e) => e.into(),
        }
    }
}

/// Where uploaded files go in the pod: the uploads directory in the agent's home.
pub fn dir() -> String {
    format!("{}/home/{UPLOADS_DIR}", crate::placement::WORKDIR)
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

async fn upload_to_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<impl IntoResponse> {
    let data = read_body(body).await?;
    let upload = create(
        &state.db,
        &user,
        Some(id),
        &query.name,
        mime_type(&headers),
        &data,
    )
    .await
    .map_err(UploadError::into_api)?;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// A file for the first message of a session the user is about to start; the new session's body names it.
async fn upload_for_new_session(
    State(state): State<AppState>,
    User(user): User,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<impl IntoResponse> {
    let data = read_body(body).await?;
    let upload = create(
        &state.db,
        &user,
        None,
        &query.name,
        mime_type(&headers),
        &data,
    )
    .await
    .map_err(UploadError::into_api)?;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// The request's body, up to [`MAX_BYTES`]; a larger one is refused before all of it is read.
async fn read_body(body: Body) -> Result<Vec<u8>, ApiError> {
    use futures::StreamExt;
    let mut stream = body.into_data_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| bad_request(format!("reading the file: {e}")))?;
        if data.len() + chunk.len() > MAX_BYTES {
            return Err(UploadError::TooBig.into_api());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// The type the file was sent as, if it's a plausible one.
fn mime_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or_default().trim())
        .filter(|v| {
            v.len() <= 100
                && v.split_once('/').is_some_and(|(t, s)| {
                    !t.is_empty()
                        && !s.is_empty()
                        && v.chars()
                            .all(|c| c.is_ascii_alphanumeric() || "/.+-_".contains(c))
                })
        })
        .unwrap_or("application/octet-stream")
}

/// The name a file is shown with: as it was uploaded, without control characters, cut short.
fn shown_name(raw: &str) -> String {
    let name: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_SHOWN_NAME)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "file".into()
    } else {
        name.to_owned()
    }
}

/// Keeps a file uploaded by `owner` to their session `session`, or for a session they're about to start (`None`),
/// under a name of its own among that session's files (or among the files waiting for a new session).
pub async fn create(
    db: &PgPool,
    owner: &str,
    session: Option<Uuid>,
    name: &str,
    mime_type: &str,
    data: &[u8],
) -> Result<Upload, UploadError> {
    if let Some(session) = session
        && crate::db::owned_session(db, session, owner)
            .await?
            .is_none()
    {
        return Err(UploadError::NotFound);
    }
    if data.len() > MAX_BYTES {
        return Err(UploadError::TooBig);
    }
    let taken: Vec<String> = sqlx::query_scalar(
        "select file_name from uploads where owner = $1 and session_id is not distinct from $2",
    )
    .bind(owner)
    .bind(session)
    .fetch_all(db)
    .await?;
    let file_name = unique(&upload_file_name(name), &taken);
    let upload = Upload {
        id: Uuid::new_v4(),
        name: shown_name(name),
        path: format!("{}/{file_name}", dir()),
        mime_type: mime_type.to_owned(),
        size: data.len() as u64,
    };
    sqlx::query(
        "insert into uploads (id, owner, session_id, name, file_name, path, mime_type, size, data) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(upload.id)
    .bind(owner)
    .bind(session)
    .bind(&upload.name)
    .bind(&file_name)
    .bind(&upload.path)
    .bind(&upload.mime_type)
    .bind(upload.size as i64)
    .bind(data)
    .execute(db)
    .await?;
    Ok(upload)
}

/// `name`, or `name` with `-2`, `-3`... before its extension, whichever isn't `taken`.
fn unique(name: &str, taken: &[String]) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    (1..)
        .map(|n| match n {
            1 => name.to_owned(),
            n => format!("{stem}-{n}{ext}"),
        })
        .find(|candidate| !taken.contains(candidate))
        .expect("a free name")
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
fn link_block(id: Uuid, name: &str, path: &str, mime_type: &str, size: i64) -> Value {
    json!({
        "type": "resource_link",
        "uri": format!("file://{path}"),
        "name": name,
        "mimeType": mime_type,
        "size": size,
        "_meta": {"sloppod": {"upload": id}},
    })
}

/// Turns the links to uploads in a prompt to `owner`'s session into the blocks the agent is sent (whatever else the
/// client put in them is replaced), and notes that a prompt refers to them, so they aren't swept.
pub async fn resolve(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    blocks: &mut [Value],
) -> Result<(), UploadError> {
    let linked: Vec<(usize, Uuid)> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| linked(b).map(|id| (i, id)))
        .collect();
    if linked.len() > MAX_PER_MESSAGE {
        return Err(UploadError::TooMany);
    }
    for (i, id) in linked {
        let row: Option<(String, String, String, i64)> = sqlx::query_as(
            "update uploads set referenced_at = coalesce(referenced_at, now()) \
             where id = $1 and owner = $2 and session_id = $3 returning name, path, mime_type, size",
        )
        .bind(id)
        .bind(owner)
        .bind(session)
        .fetch_optional(db)
        .await?;
        let (name, path, mime_type, size) = row.ok_or(UploadError::Unknown(id))?;
        blocks[i] = link_block(id, &name, &path, &mime_type, size);
    }
    Ok(())
}

/// Checks that `ids` are `owner`'s files waiting for a new session, and gives the blocks its first message links them
/// with. They're the session's once it's recorded ([`attach`]).
pub async fn for_new_session(
    db: &PgPool,
    owner: &str,
    ids: &[Uuid],
) -> Result<Vec<Value>, UploadError> {
    if ids.len() > MAX_PER_MESSAGE {
        return Err(UploadError::TooMany);
    }
    let mut blocks = Vec::new();
    for &id in ids {
        let row: Option<(String, String, String, i64)> = sqlx::query_as(
            "select name, path, mime_type, size from uploads \
             where id = $1 and owner = $2 and session_id is null",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(db)
        .await?;
        let (name, path, mime_type, size) = row.ok_or(UploadError::Unknown(id))?;
        blocks.push(link_block(id, &name, &path, &mime_type, size));
    }
    Ok(blocks)
}

/// Makes files uploaded for a new session that session's, referred to by its first message.
pub async fn attach(db: &PgPool, owner: &str, session: Uuid, ids: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "update uploads set session_id = $3, referenced_at = coalesce(referenced_at, now()) \
         where id = any($1) and owner = $2 and session_id is null",
    )
    .bind(ids)
    .bind(owner)
    .bind(session)
    .execute(db)
    .await
    .map(|_| ())
}

/// An upload a prompt links to, as delivery needs it: its name in the uploads directory, where it is (or will be),
/// and its content until it's written.
#[derive(Debug, Clone)]
pub struct Stored {
    pub file_name: String,
    pub path: String,
    pub data: Option<Vec<u8>>,
}

pub async fn stored(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<Stored>> {
    let row: Option<(String, String, Option<Vec<u8>>)> = sqlx::query_as(
        "select file_name, path, data from uploads where id = $1 and session_id = $2",
    )
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(file_name, path, data)| Stored {
        file_name,
        path,
        data,
    }))
}

/// The supervisor wrote the file to `path`: its content isn't kept any longer.
pub async fn written(db: &PgPool, id: Uuid, path: &str) -> sqlx::Result<()> {
    sqlx::query("update uploads set data = null, path = $2, written_at = now() where id = $1")
        .bind(id)
        .bind(path)
        .execute(db)
        .await
        .map(|_| ())
}

/// Forgets files no prompt referred to within a day of their upload.
pub async fn sweep(db: &PgPool) {
    let swept = sqlx::query(
        "delete from uploads where referenced_at is null and created_at < now() - interval '1 day'",
    )
    .execute(db)
    .await;
    match swept {
        Ok(done) if done.rows_affected() > 0 => {
            tracing::info!(count = done.rows_affected(), "swept unreferenced uploads")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "sweeping unreferenced uploads"),
    }
}

#[cfg(test)]
mod tests;
