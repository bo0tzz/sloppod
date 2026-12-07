//! The REST API of tags (ADR 31, `docs/api.md`, "Tags"); the tags themselves are `sloppod_db::tags`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use uuid::Uuid;

pub use sloppod_db::tags::*;

use crate::AppState;
use crate::api::{ApiResult, not_found};
use crate::db;
use crate::users::User;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/tags", get(list_tags).post(create_tag))
        .route("/tags/{id}", patch(edit_tag).delete(delete_tag))
        .route("/tags/{id}/merge", post(merge_tag))
        .route("/sessions/{id}/tags", post(tag_session))
        .route("/sessions/{id}/tags/{tag}", delete(untag_session))
}

#[derive(Deserialize)]
struct NewTag {
    name: String,
    #[serde(default)]
    rules: Vec<String>,
    instructions: Option<String>,
}

#[derive(Deserialize)]
struct TagEdit {
    name: Option<String>,
    rules: Option<Vec<String>>,
    /// `null` clears them.
    #[serde(default, deserialize_with = "crate::api::present")]
    instructions: Option<Option<String>>,
}

#[derive(Deserialize)]
struct MergeInto {
    into: Uuid,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

async fn broadcast(state: &AppState, sessions: &[Uuid]) {
    for &id in sessions {
        state.hub.broadcast_session(id).await;
    }
}

async fn list_tags(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(list(&state.db, &user).await?))
}

async fn create_tag(
    State(state): State<AppState>,
    User(user): User,
    Json(new): Json<NewTag>,
) -> ApiResult<impl IntoResponse> {
    let tag = create(
        &state.db,
        &user,
        &new.name,
        &new.rules,
        new.instructions.as_deref(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(tag)))
}

async fn edit_tag(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(change): Json<TagEdit>,
) -> ApiResult<impl IntoResponse> {
    let (tag, sessions) = edit(
        &state.db,
        &user,
        id,
        change.name.as_deref(),
        change.rules.as_deref(),
        change.instructions.as_ref().map(Option::as_deref),
    )
    .await?;
    if change.name.is_some() {
        broadcast(&state, &sessions).await;
    }
    Ok(Json(tag))
}

async fn delete_tag(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let sessions = remove(&state.db, &user, id).await?;
    broadcast(&state, &sessions).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn merge_tag(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<MergeInto>,
) -> ApiResult<impl IntoResponse> {
    let (tag, sessions) = merge(&state.db, &user, id, body.into).await?;
    broadcast(&state, &sessions).await;
    Ok(Json(tag))
}

async fn tag_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<Named>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    add_to_session(&state.db, &user, id, &body.name).await?;
    session_after(&state, id).await
}

async fn untag_session(
    State(state): State<AppState>,
    User(user): User,
    Path((id, tag)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    if !remove_from_session(&state.db, id, tag).await? {
        return Err(not_found());
    }
    session_after(&state, id).await
}

/// The session as it is after its tags changed, told to its UIs too.
async fn session_after(state: &AppState, id: Uuid) -> ApiResult<impl IntoResponse + use<>> {
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}
