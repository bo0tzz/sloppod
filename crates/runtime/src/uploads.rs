//! Files uploaded to a session (ADR 17, `docs/api.md`). The runtime keeps a file's content in the blob store (ADR 34)
//! until the session's supervisor has written it to the uploads directory in the pod, which the session hub has it do
//! just before the prompt linking to it reaches the agent. A prompt links to it with a `resource_link` block naming
//! its id. Only that link, never the file's content, goes into the session's log.

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde_json::Value;
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_db::uploads::{self as records, NewUpload, linked};
use sloppod_protocol::api::Upload;
use sloppod_protocol::link::{UPLOADS_DIR, numbered_upload_name, upload_file_name};
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, bad_request, not_found};
use crate::db;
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
    #[error("a link to an uploaded file names it by its id, a UUID")]
    NotAnId,
    #[error("{0} isn't a file uploaded to this session")]
    Unknown(Uuid),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

impl From<sqlx::Error> for UploadError {
    fn from(e: sqlx::Error) -> Self {
        UploadError::Failed(e.into())
    }
}

impl UploadError {
    pub fn into_api(self) -> ApiError {
        match self {
            UploadError::NotFound => not_found(),
            UploadError::TooBig
            | UploadError::TooMany
            | UploadError::NotAnId
            | UploadError::Unknown(_) => bad_request(self.to_string()),
            UploadError::Failed(e) => ApiError::internal(e),
        }
    }
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        match self {
            // The API's errors have no kind of their own for this; its body is theirs, with the status that says it.
            UploadError::TooBig => {
                let body = bad_request(self.to_string()).body();
                (StatusCode::PAYLOAD_TOO_LARGE, Json(body)).into_response()
            }
            e => e.into_api().into_response(),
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
) -> Result<impl IntoResponse, UploadError> {
    // The session first, so someone else's hears 404 rather than how big a file may be.
    check_session(&state.db, &user, id).await?;
    let data = read_body(body).await?;
    let upload = create(
        &state.db,
        state.blobs.as_ref(),
        &user,
        Some(id),
        &query.name,
        mime_type(&headers),
        data,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// A file for the first message of a session the user is about to start; the new session's body names it.
async fn upload_for_new_session(
    State(state): State<AppState>,
    User(user): User,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, UploadError> {
    let data = read_body(body).await?;
    let upload = create(
        &state.db,
        state.blobs.as_ref(),
        &user,
        None,
        &query.name,
        mime_type(&headers),
        data,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// Refuses a session that isn't the owner's, as one that doesn't exist.
async fn check_session(db: &PgPool, owner: &str, id: Uuid) -> Result<(), UploadError> {
    match db::owned_session(db, id, owner).await? {
        Some(_) => Ok(()),
        None => Err(UploadError::NotFound),
    }
}

/// The request's body, up to [`MAX_BYTES`]; a larger one is refused before all of it is read.
async fn read_body(body: Body) -> Result<Vec<u8>, UploadError> {
    use futures::StreamExt;
    let mut stream = body.into_data_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| UploadError::Failed(anyhow::anyhow!("reading the file: {e}")))?;
        if data.len() + chunk.len() > MAX_BYTES {
            return Err(UploadError::TooBig);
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
/// under a name of its own among that session's files (or among the files waiting for a new session). The caller
/// has checked the session is the owner's.
pub async fn create(
    db: &PgPool,
    blobs: &dyn BlobStore,
    owner: &str,
    session: Option<Uuid>,
    name: &str,
    mime_type: &str,
    data: Vec<u8>,
) -> Result<Upload, UploadError> {
    if data.len() > MAX_BYTES {
        return Err(UploadError::TooBig);
    }
    let taken = records::taken_names(db, owner, session).await?;
    let file_name = unique(&upload_file_name(name), &taken);
    let upload = Upload {
        id: Uuid::new_v4(),
        name: shown_name(name),
        path: format!("{}/{file_name}", dir()),
        mime_type: mime_type.to_owned(),
        size: data.len() as u64,
    };
    // The record first, so the sweep of content without one never takes this file's.
    records::insert(
        db,
        &NewUpload {
            id: upload.id,
            owner,
            session,
            name: &upload.name,
            file_name: &file_name,
            path: &upload.path,
            mime_type: &upload.mime_type,
            size: upload.size,
        },
    )
    .await?;
    if let Err(e) = blobs.put(&BlobKey::upload(upload.id), data).await {
        if let Err(e) = records::delete(db, upload.id).await {
            tracing::warn!(upload = %upload.id, error = %e, "forgetting an upload that wasn't kept");
        }
        return Err(UploadError::Failed(anyhow::anyhow!(
            "keeping an upload: {e}"
        )));
    }
    Ok(upload)
}

/// The first of `name`'s numbered names ([`numbered_upload_name`]) that isn't `taken`.
fn unique(name: &str, taken: &[String]) -> String {
    (1..)
        .map(|n| numbered_upload_name(name, n))
        .find(|candidate| !taken.contains(candidate))
        .expect("a free name")
}

/// Turns the links to uploads in a prompt to `owner`'s session into the blocks the agent is sent (whatever else the
/// client put in them is replaced), and notes that a prompt refers to them, so they aren't swept.
pub async fn resolve(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    blocks: &mut [Value],
) -> Result<(), UploadError> {
    if blocks.iter().any(|b| {
        b["type"] == "resource_link"
            && !b["_meta"]["sloppod"]["upload"].is_null()
            && linked(b).is_none()
    }) {
        return Err(UploadError::NotAnId);
    }
    let links: Vec<(usize, Uuid)> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| linked(b).map(|id| (i, id)))
        .collect();
    if links.len() > MAX_PER_MESSAGE {
        return Err(UploadError::TooMany);
    }
    for (i, id) in links {
        blocks[i] = records::reference(db, owner, session, id)
            .await?
            .ok_or(UploadError::Unknown(id))?;
    }
    Ok(())
}

/// Checks that `ids` are `owner`'s files waiting for a new session, and gives the blocks its first message links them
/// with. They're the session's once it's recorded (`sloppod_db::uploads::attach`).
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
        let block = records::waiting(db, owner, id)
            .await?
            .ok_or(UploadError::Unknown(id))?;
        blocks.push(block);
    }
    Ok(blocks)
}

/// Forgets files no prompt referred to within a day of their upload, and deletes the content of every file that has
/// no record still waiting for it: written already, swept, or its session deleted.
pub async fn sweep(db: &PgPool, blobs: &dyn BlobStore) {
    if let Err(e) = try_sweep(db, blobs).await {
        tracing::warn!(error = format!("{e:#}"), "sweeping uploads");
    }
}

async fn try_sweep(db: &PgPool, blobs: &dyn BlobStore) -> anyhow::Result<()> {
    let swept = records::sweep_unreferenced(db).await?;
    if !swept.is_empty() {
        tracing::info!(count = swept.len(), "swept unreferenced uploads");
    }
    let kept: Vec<(BlobKey, Uuid)> = blobs
        .list(&BlobKey::uploads())
        .await?
        .into_iter()
        .filter_map(|entry| entry.key.upload_id().map(|id| (entry.key, id)))
        .collect();
    let ids: Vec<Uuid> = kept.iter().map(|(_, id)| *id).collect();
    let needed = records::unwritten(db, &ids).await?;
    for (key, id) in kept {
        if !needed.contains(&id) {
            blobs.delete(&key).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
