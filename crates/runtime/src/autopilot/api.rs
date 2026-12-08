//! The owner's REST API for graph autopilot (`docs/api.md`, "Autopilot"). No agent tool starts or changes a run: only
//! the owner decides what runs while they're away (ADR 32).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{Run, SettingsChange, StartError, Until};
use crate::AppState;
use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::users::User;

/// How many past runs a graph's autopilot shows.
const PAST_RUNS: i64 = 20;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/work/graphs/{id}/autopilot", get(get_autopilot))
        .route("/work/graphs/{id}/autopilot/settings", put(put_settings))
        .route("/work/graphs/{id}/autopilot/runs", post(start_run))
        .route("/work/graphs/{id}/autopilot/needs/{item}", get(get_needs))
        .route("/work/autopilot/runs/{id}/stop", post(stop_run))
        .route("/autopilot/suggestions", get(get_suggestions))
}

/// A run with what it started or woke.
async fn with_sessions(state: &AppState, run: &Run) -> ApiResult<serde_json::Value> {
    let sessions = super::run_sessions(&state.db, run.id).await?;
    let mut value = json!(run);
    value["sessions"] = json!(sessions);
    value["grooming"] = json!(super::grooming(&state.db, run).await?);
    if run.stopped_at.is_none() {
        value["pace"] = json!(super::pace::last(run.id));
        value["ends_stuck_at"] = json!(run.stuck_since.map(|since| since + super::STUCK_FOR));
    }
    Ok(value)
}

/// A graph's settings, the run going and past runs.
async fn get_autopilot(
    State(state): State<AppState>,
    User(user): User,
    Path(graph): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let settings = super::settings(&state.db, &user, graph)
        .await?
        .ok_or_else(not_found)?;
    let mut current = None;
    let mut past = Vec::new();
    for run in super::runs(&state.db, graph, PAST_RUNS + 1).await? {
        let value = with_sessions(&state, &run).await?;
        if run.stopped_at.is_none() {
            current = Some(value);
        } else if past.len() < PAST_RUNS as usize {
            past.push(value);
        }
    }
    let windows = match settings.account {
        Some(account) => super::pace::windows(&state, &user, &settings, account).await?,
        None => None,
    };
    Ok(Json(json!({
        "settings": settings,
        "windows": windows,
        "run": current,
        "runs": past,
    })))
}

async fn put_settings(
    State(state): State<AppState>,
    User(user): User,
    Path(graph): Path<Uuid>,
    Json(change): Json<SettingsChange>,
) -> ApiResult<impl IntoResponse> {
    if crate::work::graph(&state.db, &user, graph).await?.is_none() {
        return Err(not_found());
    }
    let settings = super::save_settings(&state, &user, graph, change)
        .await?
        .map_err(bad_request)?;
    Ok(Json(settings))
}

/// What a run aimed at an item would work through: the items it needs that aren't done or dropped, in order. Only those
/// marked unattended are started.
async fn get_needs(
    State(state): State<AppState>,
    User(user): User,
    Path((graph, item)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    let items = crate::work::needs(&state.db, &user, graph, item)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
struct NewRun {
    /// When the owner wants the account back (RFC 3339).
    #[serde(default)]
    ends_at: Option<DateTime<Utc>>,
    /// The item to aim at instead: the run goes until it's done.
    #[serde(default)]
    target: Option<Uuid>,
    /// With a target, also start a session that grooms what it needs that isn't marked unattended.
    #[serde(default)]
    groom: bool,
}

async fn start_run(
    State(state): State<AppState>,
    User(user): User,
    Path(graph): Path<Uuid>,
    Json(new): Json<NewRun>,
) -> ApiResult<impl IntoResponse> {
    if crate::work::graph(&state.db, &user, graph).await?.is_none() {
        return Err(not_found());
    }
    let until = match (new.ends_at, new.target) {
        (Some(at), None) => Until::Time(at),
        (None, Some(item)) => Until::Done(item),
        _ => {
            return Err(bad_request(
                "give either ends_at or target: a run aimed at an item goes until it's done",
            ));
        }
    };
    if new.groom && new.target.is_none() {
        return Err(bad_request(
            "only a run aimed at an item grooms what it needs",
        ));
    }
    let mut run = super::start(&state, &user, graph, until)
        .await
        .map_err(|e| match e {
            StartError::Invalid(why) => bad_request(why),
            StartError::Conflict(why) => ApiError(StatusCode::CONFLICT, why),
            StartError::Failed(e) => ApiError::from(format!("{e:#}")),
        })?;
    // Its first sessions start now rather than at the next pass.
    let starting = state.clone();
    tokio::spawn(async move { super::pass(&starting).await });
    // The run stands whether or not its groomer starts: it works through what's marked meanwhile.
    let mut groom_error = None;
    if new.groom {
        match super::groom(&state, &run).await {
            Ok(groomer) => run.groomer = groomer,
            Err(e) => {
                tracing::warn!(run = %run.id, "starting a run's grooming session: {e:#}");
                groom_error = Some(format!("{e:#}"));
            }
        }
    }
    let mut value = with_sessions(&state, &run).await?;
    if let Some(error) = groom_error {
        value["groom_error"] = json!(error);
    }
    Ok((StatusCode::CREATED, Json(value)))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Sessions {
    /// They carry on as ordinary sessions, no longer held to the run.
    Finish,
    /// They're told to wrap up now, and parked and held 20 minutes later, as at the run's end.
    WrapUp,
    /// They're parked now and held, as at the run's end.
    Park,
}

#[derive(Deserialize)]
struct Stop {
    sessions: Sessions,
}

async fn stop_run(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(stop): Json<Stop>,
) -> ApiResult<impl IntoResponse> {
    let run = super::run(&state.db, &user, id)
        .await?
        .ok_or_else(not_found)?;
    if run.stopped_at.is_some() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "the run has stopped already".into(),
        ));
    }
    match stop.sessions {
        Sessions::WrapUp => {
            super::wind_down(&state.db, run.id).await?;
            // They're told now rather than at the next pass.
            let telling = state.clone();
            tokio::spawn(async move { super::pass(&telling).await });
        }
        sessions => {
            super::stop(
                &state,
                &run,
                "stopped",
                matches!(sessions, Sessions::Finish),
            )
            .await?;
        }
    }
    let run = super::run(&state.db, &user, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(with_sessions(&state, &run).await?))
}

/// The runs suggested now, before an account's weekly reset.
async fn get_suggestions(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(super::suggest::suggestions(&state, &user).await?))
}
