//! The REST API of session presets (`docs/api.md`, "Presets"); what they hold and how it's checked is
//! `sloppod_lifecycle::presets`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use sloppod_db::presets as records;
use sloppod_lifecycle::presets::{self, to_api};
use sloppod_protocol::api::PresetChange;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiResult, not_found};
use crate::users::User;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/presets", get(list_presets).post(add_preset))
        .route(
            "/presets/{id}",
            get(get_preset).put(replace_preset).delete(delete_preset),
        )
}

async fn list_presets(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let list = records::list(&state.db, &user).await?;
    Ok(Json(list.iter().map(to_api).collect::<Vec<_>>()))
}

async fn get_preset(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let preset = records::get(&state.db, &user, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(to_api(&preset)))
}

async fn add_preset(
    State(state): State<AppState>,
    User(user): User,
    Json(change): Json<PresetChange>,
) -> ApiResult<impl IntoResponse> {
    let preset = presets::add(&state, &user, change).await?;
    Ok((StatusCode::CREATED, Json(preset)))
}

async fn replace_preset(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(change): Json<PresetChange>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(presets::replace(&state, &user, id, change).await?))
}

async fn delete_preset(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    if !records::remove(&state.db, &user, id).await? {
        return Err(not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}
