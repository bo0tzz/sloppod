//! REST API (`docs/api.md`).

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use serde::Deserialize;
use serde_json::json;
use sloppod_contracts::{Grant, capability};
use sloppod_protocol::api::{
    Decision, NewCredential, NewSession, NewStandingApproval, PromptImage, ProposalStatus,
    ReviewPolicy, StartingGrant,
};
use uuid::Uuid;

pub(crate) use crate::starting::{accessible_repos, default_title, derive_repo, refusal};
pub use sloppod_base::api_error::{ApiError, ApiResult, bad_request, not_found};

use crate::proposals::{self, DecideError, Verdict};
use crate::session::ParkError;
use crate::users::User;
use crate::{AppState, db, debug_bundle, lifecycle, quota, reviews, subsessions};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/me", get(me))
        .route("/image-link", post(image_link))
        .route("/settings", get(get_settings).put(put_settings))
        .route(
            "/sessions",
            get(list_sessions)
                .post(create_session)
                .layer(axum::extract::DefaultBodyLimit::max(NEW_SESSION_BYTES)),
        )
        .route("/sessions/suggest", post(suggest_session))
        .route(
            "/sessions/{id}",
            get(get_session)
                .patch(update_session)
                .delete(delete_session),
        )
        .route("/sessions/{id}/repos", post(add_repo))
        .route("/sessions/{id}/grants", post(add_grant))
        .route(
            "/sessions/{id}/grants/{grant}",
            axum::routing::patch(change_grant).delete(revoke_grant),
        )
        .route("/sessions/deleted", get(list_deleted_sessions))
        .route("/sessions/{id}/restore", post(restore_session))
        .route("/sessions/{id}/park", post(park_session))
        .route("/sessions/{id}/wake", post(wake_session))
        .route("/sessions/{id}/restart", post(restart_session))
        .route("/sessions/{id}/previews", post(crate::previews::mint))
        .route("/previews/logins", delete(crate::previews::end_logins))
        .route("/sessions/{id}/archive", post(archive_session))
        .route("/sessions/{id}/review", put(set_review))
        .route("/sessions/{id}/volume", put(set_volume))
        .route("/sessions/{id}/history/verify", post(verify_history))
        .route("/storage", get(list_storage))
        .route("/sessions/{id}/debug-bundle", get(debug_bundle))
        .route("/sessions/{id}/read", put(set_read))
        .route("/sessions/{id}/work-done", get(work_done))
        .route("/sessions/{id}/highlights", get(list_highlights))
        .route("/sessions/{id}/shown", get(crate::shown::list_api))
        .route("/sessions/{id}/shown/{shown}", get(crate::shown::open_api))
        .route(
            "/sessions/{id}/shown/{shown}/publish",
            post(crate::publications::publish_api),
        )
        .route(
            "/sessions/{id}/shown/{shown}/publish/{publication}",
            post(crate::publications::republish_api),
        )
        .route(
            "/sessions/{id}/shown/{shown}/open",
            post(crate::publications::handlers::open_api),
        )
        .route("/publications", get(crate::publications::list_api))
        .route(
            "/handlers",
            get(crate::publications::handlers::list_api)
                .post(crate::publications::handlers::add_api),
        )
        .route(
            "/handlers/{id}",
            delete(crate::publications::handlers::remove_api),
        )
        .route(
            "/publications/{id}",
            delete(crate::publications::revoke_api),
        )
        .route(
            "/publications/snapshots/{id}",
            get(crate::publications::snapshot_api),
        )
        .route(
            "/publications/snapshots/{id}/files/{*path}",
            get(crate::publications::snapshot_download_api),
        )
        .route("/sessions/{id}/waits", get(crate::waits::list_api))
        .route("/sessions/{id}/waits/{wait}", delete(crate::waits::end_api))
        .route(
            "/sessions/{id}/highlights/{highlight}/seen",
            post(mark_highlight_seen),
        )
        .route(
            "/sessions/{id}/highlights/{highlight}/snooze",
            post(snooze_highlight),
        )
        .route("/sessions/{id}/secret-requests", get(crate::secrets::list))
        .route(
            "/sessions/{id}/secret-requests/{request}/seal",
            post(crate::secrets::seal),
        )
        .route(
            "/sessions/{id}/secret-requests/{request}/decline",
            post(crate::secrets::decline),
        )
        .route("/repos", get(repos))
        .route(
            "/credentials",
            get(list_credentials).post(create_credential),
        )
        .route("/credentials/{id}", delete(delete_credential))
        .route(
            "/capabilities",
            get(list_definitions).post(create_definition),
        )
        .route("/capabilities/offered", get(list_offered).post(add_offered))
        .route("/kube", get(kube_offer))
        .route("/namespace", get(namespace_offer))
        .route("/kube/check", post(kube_check))
        .route(
            "/capabilities/{id}",
            delete(delete_definition).patch(update_definition),
        )
        .route(
            "/capabilities/{id}/oauth",
            get(crate::oauth::get_discovery).post(crate::oauth::start),
        )
        .route("/credentials/{id}/default", post(default_credential))
        .route("/credentials/{id}/webhook-secret", put(set_webhook_secret))
        .route("/credentials/{id}/refresh", post(refresh_credential))
        .route("/credentials/{id}/resets/use", post(use_reset))
        .route("/credentials/{id}/secret", put(replace_secret))
        .route("/quotas", get(list_quotas))
        .route("/spend", get(get_spend))
        .route(
            "/standing-approvals",
            get(list_standing_approvals).post(create_standing_approval),
        )
        .route("/standing-approvals/{id}", delete(revoke_standing_approval))
        .route("/hosts", get(list_hosts).post(add_host))
        .route("/hosts/{host}", delete(remove_host))
        .route("/proposals", get(list_proposals))
        .route("/proposals/{id}", get(get_proposal))
        .route("/proposals/{id}/reviews", get(list_reviews))
        .route("/proposals/{id}/approve", post(approve))
        .route("/proposals/{id}/reject", post(reject))
        .route("/proposals/{id}/change-requests", get(list_change_requests))
        .merge(crate::dashboard::routes())
        .merge(crate::work::api::routes())
        .merge(crate::costs::routes())
        .merge(crate::autopilot::api::routes())
        .merge(crate::board::routes())
        .merge(crate::tags::routes())
        .merge(crate::uploads::routes())
        .merge(crate::skills::routes())
        .merge(crate::presets::routes())
        .layer(axum::middleware::map_response(
            sloppod_base::api_error::typed_rejections,
        ))
}

/// Edits that don't apply are the request's fault, a decided proposal is a conflict, and the rest is ours.
fn decide_error(e: DecideError) -> ApiError {
    match e {
        DecideError::Invalid(message) => bad_request(message),
        DecideError::Decided | DecideError::Moved | DecideError::Stale(_) => {
            ApiError::conflict(e.to_string())
        }
        DecideError::Failed(e) => e.into(),
    }
}

/// A session that's in a turn or deleted can't be parked: a conflict, not a failure.
fn park_error(e: ParkError) -> ApiError {
    match e {
        ParkError::InTurn | ParkError::Stopped | ParkError::Woke => {
            ApiError::conflict(e.to_string())
        }
        ParkError::Failed(e) => e.into(),
    }
}

async fn me(State(state): State<AppState>, User(user): User) -> impl IntoResponse {
    Json(json!({
        "user": user,
        "version": state.config.version,
        "build": state.config.build,
        "previews": state.config.preview_domain.is_some(),
    }))
}

#[derive(Deserialize)]
struct ImageLinkBody {
    url: String,
}

/// The image at a link the user put in a prompt (#282), fetched by the runtime since the browser can't read it across
/// origins; the UI scales it as it does a pasted image. Not an image is invalid, a link the runtime won't fetch from
/// forbidden, and one whose server fails upstream.
async fn image_link(User(_): User, Json(body): Json<ImageLinkBody>) -> ApiResult<Response> {
    use axum::http::header;
    match crate::fetch::PUBLIC.image(&body.url).await {
        Ok(image) => Ok((
            [
                (header::CONTENT_TYPE, image.mime_type),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
                (header::CONTENT_DISPOSITION, "attachment".into()),
                (header::CONTENT_SECURITY_POLICY, "sandbox".into()),
            ],
            image.bytes,
        )
            .into_response()),
        Err(e @ crate::fetch::FetchError::NotImage(_)) => Err(ApiError::invalid(e.to_string())),
        Err(e @ crate::fetch::FetchError::Refused(_)) => Err(ApiError::forbidden(e.to_string())),
        Err(e @ crate::fetch::FetchError::Failed(_)) => Err(ApiError::upstream(e.to_string())),
    }
}

/// The models the agent offered, from a `configOptions` list; options may be grouped.
fn offered_models(agent_state: &serde_json::Value) -> Vec<serde_json::Value> {
    let options = agent_state["configOptions"]
        .as_array()
        .into_iter()
        .flatten();
    let Some(model) = options.into_iter().find(|o| o["id"] == "model") else {
        return Vec::new();
    };
    model["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|o| match o["options"].as_array() {
            Some(group) => group.clone(),
            None => vec![o.clone()],
        })
        .filter(|o| o["value"].is_string())
        .map(|o| json!({"value": o["value"], "name": o["name"].as_str().or(o["value"].as_str())}))
        .collect()
}

async fn settings(state: &AppState, user: &str) -> ApiResult<serde_json::Value> {
    let model = db::user_model(&state.db, user).await?;
    let mut models = db::latest_agent_state(&state.db, user, None)
        .await?
        .map(|s| offered_models(&s))
        .unwrap_or_default();
    // The models of the user's endpoints too (#461), named by their ids.
    models.extend(
        state
            .providers
            .offered(user)
            .await
            .into_iter()
            .map(|m| serde_json::json!({"value": m.value, "name": m.name})),
    );
    let review = db::user_review(&state.db, user).await?;
    let timezone = db::user_timezone(&state.db, user).await?;
    let sub_session_model = db::user_sub_session_model(&state.db, user).await?;
    let instructions = db::user_instructions(&state.db, user).await?;
    let session_budget = db::user_session_budget(&state.db, user).await?;
    let suggest = crate::autopilot::suggest::prefs(&state.db, user).await?;
    // Each agent's own models, from a session of it: a session on an endpoint's model offers its agent's (#461).
    let mut agent_models = serde_json::Map::new();
    for agent in state.agents.names() {
        if let Some(agent_state) = db::latest_agent_state(&state.db, user, Some(agent)).await? {
            agent_models.insert(agent.to_owned(), offered_models(&agent_state).into());
        }
    }
    Ok(
        json!({"model": model, "sub_session_model": sub_session_model, "models": models, "agent_models": agent_models, "review": review, "timezone": timezone, "instructions": instructions, "session_budget": session_budget, "autopilot_suggest_hours": suggest.within_hours}),
    )
}

/// Deserializes a field that's present, so `Option<Option<T>>` tells an absent field from a null one.
pub(crate) fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn review_policy(review: &str) -> ApiResult<ReviewPolicy> {
    review.parse().map_err(|_| {
        let policies: Vec<_> = ReviewPolicy::ALL.iter().map(|p| p.as_str()).collect();
        bad_request(format!("review must be one of {}", policies.join(", ")))
    })
}

async fn get_settings(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(settings(&state, &user).await?))
}

/// How long a user's own instructions may be: they go into every session's context.
const MAX_INSTRUCTIONS: usize = crate::tags::MAX_INSTRUCTIONS;

/// Fields left out stay as they are.
#[derive(Deserialize)]
struct SettingsUpdate {
    #[serde(default, deserialize_with = "present")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    sub_session_model: Option<Option<String>>,
    review: Option<String>,
    timezone: Option<String>,
    #[serde(default, deserialize_with = "present")]
    instructions: Option<Option<String>>,
    /// The most a session on an endpoint's model may spend, in dollars (#461); `null` for no limit.
    #[serde(default, deserialize_with = "present")]
    session_budget: Option<Option<f64>>,
    /// When a run is suggested before an account's weekly reset (ADR 32): the reset within this many hours, 0 for never.
    autopilot_suggest_hours: Option<i32>,
}

async fn put_settings(
    State(state): State<AppState>,
    User(user): User,
    Json(update): Json<SettingsUpdate>,
) -> ApiResult<impl IntoResponse> {
    // Checked before anything is written, so a bad field doesn't leave the others half applied.
    let review = update.review.as_deref().map(review_policy).transpose()?;
    if let Some(Some(budget)) = update.session_budget
        && !(budget.is_finite() && budget > 0.0)
    {
        return Err(bad_request(
            "session_budget is a number of dollars above 0, or null",
        ));
    }
    let timezone = update
        .timezone
        .as_deref()
        .map(|name| {
            name.trim()
                .parse::<chrono_tz::Tz>()
                .map_err(|_| bad_request(format!("{name} isn't a timezone, e.g. Europe/Amsterdam")))
        })
        .transpose()?;
    let suggest = match update.autopilot_suggest_hours {
        Some(within_hours) => {
            let prefs = crate::autopilot::suggest::Prefs { within_hours };
            crate::autopilot::suggest::check_prefs(prefs).map_err(bad_request)?;
            Some(prefs)
        }
        None => None,
    };
    let instructions = match &update.instructions {
        Some(Some(text)) if text.len() > MAX_INSTRUCTIONS => {
            return Err(bad_request(format!(
                "instructions are at most {} KiB",
                MAX_INSTRUCTIONS / 1024
            )));
        }
        Some(text) => Some(text.as_deref().map(str::trim).filter(|t| !t.is_empty())),
        None => None,
    };
    if let Some(model) = &update.model {
        let model = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
        db::set_user_model(&state.db, &user, model).await?;
    }
    if let Some(model) = &update.sub_session_model {
        let model = model.as_deref().map(str::trim).filter(|m| !m.is_empty());
        db::set_user_sub_session_model(&state.db, &user, model).await?;
    }
    if let Some(review) = review {
        db::set_user_review(&state.db, &user, review).await?;
    }
    if let Some(budget) = update.session_budget {
        db::set_user_session_budget(&state.db, &user, budget).await?;
    }
    if let Some(timezone) = timezone {
        db::set_user_timezone(&state.db, &user, timezone.name()).await?;
    }
    if let Some(instructions) = instructions {
        db::set_user_instructions(&state.db, &user, instructions).await?;
    }
    if let Some(prefs) = suggest {
        crate::autopilot::suggest::save_prefs(&state.db, &user, prefs).await?;
    }
    Ok(Json(settings(&state, &user).await?))
}

async fn list_sessions(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let rows = db::list_sessions(&state.db, &user).await?;
    Ok(Json(state.hub.sessions_api(&rows).await))
}

async fn get_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Repositories the user's GitHub App can act on; none without one.
#[derive(Deserialize)]
struct AddRepo {
    repo: String,
    /// One of the owner's GitHub tokens to act with on it (ADR 29), by id; none for the GitHub App.
    #[serde(default)]
    credential: Option<String>,
    /// `named` to have the session name its own branches there, each granted by a person (ADR 2, 2026-12-10), rather
    /// than push its session branch (`session`, the default). Only for a repository it can't push to yet.
    #[serde(default)]
    branches: Option<String>,
}

#[derive(Deserialize)]
struct NewGrant {
    capability: String,
    /// For `work`: `{graph, level?}`. For a server a source offers: `{offered}`, its reference, granted as the
    /// owner's definition following it, added as `capability` if they have none yet.
    #[serde(default)]
    params: serde_json::Value,
    /// RFC 3339; none: it doesn't run out.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Deserialize)]
struct GrantChange {
    /// A new expiry: a time, or `null` for none. Absent leaves it.
    #[serde(default, deserialize_with = "present")]
    expires_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
    /// Narrows the grant, e.g. a repository the session can push to becomes read only.
    #[serde(default)]
    narrow: bool,
    /// The accounts a model grant acts with, in order (ADR 29): putting another first is the account switch of ADR 20.
    #[serde(default)]
    credentials: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct SessionChange {
    /// A title the user chose; the agent doesn't rename the session after this.
    title: Option<String>,
    /// Pins or unpins it (ADR 25).
    pinned: Option<bool>,
}

/// Renames, pins or unpins a session.
async fn update_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<SessionChange>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let title = body.title.as_deref().map(str::trim);
    if let Some(title) = title
        && (title.is_empty()
            || title.contains('\n')
            || title.chars().count() > crate::mcp::NAME_LIMIT)
    {
        return Err(bad_request(format!(
            "a title is one line of 1 to {} characters",
            crate::mcp::NAME_LIMIT
        )));
    }
    if let Some(title) = title {
        db::set_custom_title(&state.db, id, title).await?;
    }
    if let Some(pinned) = body.pinned {
        db::set_pinned(&state.db, id, pinned).await?;
    }
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

#[derive(Deserialize)]
struct SetReview {
    review: String,
}

/// Sets whether a session's proposals are reviewed by another model first (ADR 24).
async fn set_review(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<SetReview>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    db::set_session_review(&state.db, id, review_policy(&body.review)?).await?;
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

#[derive(Deserialize)]
struct SetVolume {
    kept: bool,
}

/// Every session volume the cluster holds that the user should see: their sessions' and those of unknown sessions.
async fn list_storage(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(crate::storage::storage(&state, &user).await?))
}

/// Keeps a stopped session's volume, or lets it be removed a week after the session stopped (#455).
async fn set_volume(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<SetVolume>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    if !db::set_volume_kept(&state.db, id, body.kept).await? {
        return Err(ApiError::conflict(
            "the volume is being removed, or already is",
        ));
    }
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Gives a session write access to another repository and tells its agent.
async fn add_repo(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<AddRepo>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let wanted = body.repo.trim();
    if let Some(credential) = body.credential.as_deref() {
        return add_repo_as(
            &state,
            &user,
            id,
            wanted,
            credential,
            body.branches.as_deref(),
        )
        .await;
    }
    let access = crate::starting::access_by_default(&state, &user, wanted)
        .await?
        .map_err(bad_request)?;
    // On a Forgejo, one of the user's bots; a session that can push there already keeps who it acts as.
    if let Some(bot) = access.token {
        let context = session.context();
        if context.writable_repo_for(&access.repo).is_some() {
            proposals::effective_branches(&context, &access.repo, body.branches.as_deref())
                .map_err(|e| bad_request(e.0))?;
            return Ok(Json(state.hub.session_api(&session).await));
        }
        return grant_acting_as(&state, id, &access.repo, &bot, body.branches.as_deref()).await;
    }
    let repo = access.repo;
    let branches = body.branches.as_deref();
    crate::github::names::writable_repo_params(&repo, id, branches).map_err(bad_request)?;
    let branches = proposals::effective_branches(&session.context(), &repo, branches)
        .map_err(|e| bad_request(e.0))?;
    if proposals::grant_repo(&state.db, &session.context(), &repo, branches).await? {
        lifecycle::repo_granted(&state, id, &repo).await;
        state.hub.broadcast_session(id).await;
        state
            .hub
            .notify_info(
                id,
                format!(
                    "sloppod: the user gave this session write access to {repo}. {}",
                    proposals::repo_granted(&repo, id, branches)
                ),
            )
            .await;
    }
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Has a session act on `repo` with one of the owner's GitHub or Forgejo tokens (ADR 29): write access to it if the session
/// lacks it, and its grant switched to the token. Only the owner does this; the token has to reach the repository.
async fn add_repo_as(
    state: &AppState,
    user: &str,
    id: Uuid,
    wanted: &str,
    credential: &str,
    branches: Option<&str>,
) -> ApiResult<Json<sloppod_protocol::api::Session>> {
    let (row, repo) = state
        .credentials
        .repository_token_reaching(user, credential, wanted)
        .await?
        .ok_or_else(|| {
            bad_request(format!(
                "that isn't one of your {} tokens",
                sloppod_contracts::forge::forge_of(wanted)
            ))
        })?;
    let repo =
        repo.ok_or_else(|| bad_request(format!("the token {} doesn't reach {wanted}", row.name)))?;
    grant_acting_as(state, id, &repo, &row, branches).await
}

/// Has a session act on `repo` with `token`, checked to reach it, and tells its agent.
async fn grant_acting_as(
    state: &AppState,
    id: Uuid,
    repo: &str,
    token: &crate::credentials::CredentialRow,
    branches: Option<&str>,
) -> ApiResult<Json<sloppod_protocol::api::Session>> {
    crate::github::names::writable_repo_params(repo, id, branches).map_err(bad_request)?;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    let branches = proposals::effective_branches(&session.context(), repo, branches)
        .map_err(|e| bad_request(e.0))?;
    proposals::grant_repo_as(&state.db, &session.context(), repo, token, branches).await?;
    lifecycle::repo_granted(state, id, repo).await;
    state.hub.broadcast_session(id).await;
    state
        .hub
        .notify_info(
            id,
            format!(
                "sloppod: the user gave this session write access to {repo}. {}",
                proposals::repo_granted_as(repo, token, id, branches)
            ),
        )
        .await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Grants a session a capability it doesn't hold (ADR 2), from its owner. Repositories go through `add_repo`.
async fn add_grant(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<NewGrant>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let capability = body.capability.trim();
    // A built-in, one of the capabilities the owner defined, or a server a source offers, which becomes one.
    // Nothing is added until the request is found good.
    let adoption = match body.params.get("offered").and_then(|r| r.as_str()) {
        Some(reference) => Some(
            crate::definitions::adopt(&state.db, &state.sources, &user, capability, reference)
                .await?
                .map_err(|refused| refusal(refused, capability, reference))?,
        ),
        None => None,
    };
    let defined = adoption.as_ref().map(|a| a.definition.clone());
    let mut replaces = false;
    // A namespace grant is checked against the one held as read here, and changed only while that's still so.
    let mut context = session.context();
    let held_namespace = if capability == sloppod_contracts::capability::NAMESPACE {
        let live = sloppod_db::kube::live_namespace_grant(&state.db, id).await?;
        context
            .grants
            .retain(|g| g.capability != sloppod_contracts::capability::NAMESPACE);
        if let Some((_, held)) = &live {
            context.grants.push(sloppod_contracts::Grant::new(
                sloppod_contracts::capability::NAMESPACE,
                held.clone(),
            ));
        }
        live
    } else {
        None
    };
    let grant = match crate::grants::to_give(
        &state.db,
        &user,
        &context,
        capability,
        &body.params,
        defined,
        &lifecycle::reserved_hosts(&state),
        &state.kube_access,
    )
    .await?
    {
        Ok(giving) if !giving.raises => giving.grant,
        // Another quota for the session's own namespace changes it in place (ADR 13, 2026-12-22).
        Ok(giving) if giving.grant.capability == sloppod_contracts::capability::NAMESPACE => {
            replaces = true;
            giving.grant
        }
        Ok(giving) => {
            return Err(ApiError::conflict(format!(
                "the session already has {}",
                giving.grant.capability
            )));
        }
        Err(crate::grants::Refusal::NotGrantable(why) | crate::grants::Refusal::Invalid(why)) => {
            return Err(bad_request(why));
        }
        Err(crate::grants::Refusal::Held(why)) => return Err(ApiError::conflict(why)),
    };
    // A `kube` grant from the grants list names what its preview checked it as, so a level's rules or the namespaces
    // changing since grant nothing the owner didn't see (ADR 2).
    if grant.capability == sloppod_contracts::capability::KUBE
        && let Some(seen) = body.params.get("checked").and_then(|c| c.as_str())
        && seen != sloppod_base::kube_access::params_hash(&grant.params)
    {
        return Err(ApiError::conflict(
            "what this grant reaches changed since it was checked; check it again",
        ));
    }
    if body.expires_at.is_some_and(|at| at <= chrono::Utc::now()) {
        return Err(bad_request("expires_at is in the past"));
    }
    let expires_at = if grant.capability == sloppod_contracts::capability::KUBE {
        sloppod_base::kube_access::bounded_expiry(
            &grant.params,
            body.expires_at,
            state.kube_access.settings.max_write_hours,
            chrono::Utc::now(),
        )
        .map_err(bad_request)?
    } else {
        body.expires_at
    };
    if let Some(adoption) = &adoption {
        crate::definitions::add_adopted(&state.db, &user, std::slice::from_ref(adoption))
            .await?
            .map_err(ApiError::conflict)?;
    }
    if grant.capability == sloppod_contracts::capability::BRANCH {
        let named = grant
            .param("repo")
            .is_some_and(|repo| session.context().names_branches(repo));
        match db::grant_branch_once(&state.db, id, &grant, expires_at, named).await? {
            db::BranchGranted::Granted => {}
            db::BranchGranted::Held => {
                return Err(ApiError::conflict("the session already has that branch"));
            }
            db::BranchGranted::HeldElsewhere(holder) => {
                return Err(ApiError::conflict(format!(
                    "another session ({holder}) holds that branch"
                )));
            }
        }
    } else if grant.capability == sloppod_contracts::capability::HOST {
        if !db::grant_host(&state.db, id, &grant, expires_at).await? {
            return Err(ApiError::conflict("the session already reaches that host"));
        }
    } else if grant.capability == sloppod_contracts::capability::NAMESPACE {
        // Changed in place when it raises the one held, granted once otherwise: two at once can't make two.
        let done = if replaces {
            match &held_namespace {
                Some((held, params)) => {
                    sloppod_db::kube::replace_namespace_grant(
                        &state.db,
                        id,
                        *held,
                        &params["quota"],
                        &grant,
                        expires_at,
                    )
                    .await?
                }
                None => false,
            }
        } else {
            sloppod_db::kube::grant_namespace_once(&state.db, id, &grant, expires_at).await?
        };
        if !done {
            return Err(ApiError::conflict(if replaces {
                "the session's namespace grant was revoked or changed since; look again"
            } else {
                "the session was granted a namespace meanwhile"
            }));
        }
    } else {
        db::grant(&state.db, id, &grant, expires_at).await?;
    }
    let what = format!(
        "the user granted this session {}",
        crate::grants::granted(&grant)
    );
    lifecycle::grants_changed(&state, id, &what).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok((
        StatusCode::CREATED,
        Json(state.hub.session_api(&session).await),
    ))
}

/// Extends, shortens or clears a grant's expiry, narrows it, or changes the accounts a model grant acts with.
async fn change_grant(
    State(state): State<AppState>,
    User(user): User,
    Path((id, grant_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<GrantChange>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let grant = db::session_grant(&state.db, id, grant_id)
        .await?
        .ok_or_else(not_found)?;
    // Everything is checked before anything is written, and then written together.
    if !body.narrow && body.expires_at.is_none() && body.credentials.is_none() {
        return Err(bad_request("give expires_at, narrow or credentials"));
    }
    if body
        .expires_at
        .flatten()
        .is_some_and(|at| at <= chrono::Utc::now())
    {
        return Err(bad_request(
            "expires_at is in the past; revoke the grant instead",
        ));
    }
    // Kubernetes access that writes is extended a few hours at a time, never made standing (ADR 2), and stored as
    // capped.
    let mut expires_at = body.expires_at;
    if grant.capability == sloppod_contracts::capability::KUBE
        && let Some(asked) = body.expires_at
    {
        expires_at = Some(
            sloppod_base::kube_access::bounded_expiry(
                &grant.params,
                asked,
                state.kube_access.settings.max_write_hours,
                chrono::Utc::now(),
            )
            .map_err(bad_request)?,
        );
        if asked.is_none() && grant.params["writes"] != false {
            return Err(bad_request(
                "Kubernetes access that writes always runs out; extend it with a later expires_at",
            ));
        }
    }
    let narrower = match body.narrow {
        true => Some(
            crate::grants::narrowed(&grant)
                .ok_or_else(|| bad_request("this grant can't be narrowed"))?,
        ),
        false => None,
    };
    let accounts = match &body.credentials {
        Some(ids) => Some(
            crate::grants::accounts_given(&state.credentials, &user, &grant, ids)
                .await?
                .map_err(bad_request)?,
        ),
        None => None,
    };
    let params = match &accounts {
        Some(accounts) => {
            let mut params = narrower.clone().unwrap_or_else(|| grant.params.clone());
            params["credentials"] = json!(
                accounts
                    .iter()
                    .map(|a| a.id.to_string())
                    .collect::<Vec<_>>()
            );
            Some(params)
        }
        None => narrower.clone(),
    };
    db::change_grant(&state.db, id, grant_id, params.as_ref(), expires_at).await?;
    let mut changes = Vec::new();
    if let Some(params) = narrower {
        let narrowed = Grant {
            params,
            ..grant.clone()
        };
        changes.push(format!(
            "narrowed to: {}",
            crate::grants::describe(&narrowed)
        ));
    }
    if let Some(expires_at) = expires_at {
        changes.push(match expires_at {
            Some(at) => format!("now runs out at {}", at.to_rfc3339()),
            None => "no longer runs out".to_owned(),
        });
    }
    if let Some(accounts) = &accounts {
        let names: Vec<&str> = accounts.iter().map(|a| a.name.as_str()).collect();
        changes.push(format!(
            "now acts with the {} credential {} (then, in order: {})",
            accounts[0].kind,
            names[0],
            if names.len() > 1 {
                names[1..].join(", ")
            } else {
                "none".into()
            }
        ));
    }
    let what = format!(
        "the user changed this session's grant {} ({}): {}.",
        grant.capability,
        crate::grants::describe(&grant),
        changes.join("; ")
    );
    lifecycle::grants_changed(&state, id, &what).await;
    if accounts.is_some() {
        crate::limits::switched(&state, id).await;
    }
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Revokes a grant; it stops counting at once, at the authorizer.
async fn revoke_grant(
    State(state): State<AppState>,
    User(user): User,
    Path((id, grant_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let grant = db::revoke_grant(&state.db, id, grant_id)
        .await?
        .ok_or_else(not_found)?;
    let what = format!(
        "the user revoked this session's grant {}: {}",
        grant.capability,
        crate::grants::describe(&grant)
    );
    lifecycle::grants_changed(&state, id, &what).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

async fn repos(State(state): State<AppState>, User(user): User) -> ApiResult<impl IntoResponse> {
    Ok(Json(accessible_repos(&state, &user).await?))
}

/// The most images a first message carries, as the UI allows for any message.
const MAX_IMAGES: usize = 10;
/// The largest image, base64-encoded, the model's API takes.
const MAX_IMAGE_DATA: usize = 5 << 20;
/// A new session's body: up to [`MAX_IMAGES`] images, and room for the rest.
const NEW_SESSION_BYTES: usize = MAX_IMAGES * MAX_IMAGE_DATA + (1 << 20);

/// A first message's images as ACP image blocks, or why they can't be sent.
fn image_blocks(images: &[PromptImage]) -> Result<Vec<serde_json::Value>, String> {
    use base64::Engine;
    if images.len() > MAX_IMAGES {
        return Err(format!("a message carries at most {MAX_IMAGES} images"));
    }
    images
        .iter()
        .map(|image| {
            if !matches!(
                image.mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                return Err(format!(
                    "{} isn't an image type the model takes",
                    image.mime_type
                ));
            }
            if image.data.len() > MAX_IMAGE_DATA
                || base64::engine::general_purpose::STANDARD
                    .decode(&image.data)
                    .is_err()
            {
                return Err("an image is too big or isn't base64".into());
            }
            let mut block =
                json!({"type": "image", "mimeType": image.mime_type, "data": image.data});
            if let Some(uri) = &image.uri {
                block["uri"] = json!(uri);
            }
            Ok(block)
        })
        .collect()
}

async fn create_session(
    State(state): State<AppState>,
    User(user): User,
    request: crate::traces::Request,
    Json(new): Json<NewSession>,
) -> ApiResult<impl IntoResponse> {
    let requested_at = chrono::Utc::now();
    let prompt = new.prompt.trim();
    if prompt.is_empty() && new.images.is_empty() && new.uploads.is_empty() {
        return Err(bad_request("a session starts from a message"));
    }
    let mut images = image_blocks(&new.images).map_err(bad_request)?;
    let files = crate::uploads::for_new_session(&state.db, &user, &new.uploads)
        .await
        .map_err(crate::uploads::UploadError::into_api)?;
    if new.tags.len() > sloppod_lifecycle::presets::MAX_TAGS {
        return Err(bad_request(format!(
            "a session starts with at most {} tags",
            sloppod_lifecycle::presets::MAX_TAGS
        )));
    }
    for tag in &new.tags {
        crate::tags::check_name(tag)?;
    }
    let agent = new.agent.as_deref().unwrap_or("claude-code");
    let Some(adapter) = state.agents.get(agent) else {
        return Err(bad_request(format!("there's no agent called {agent}")));
    };
    let given = new
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let model = match given {
        Some(model) => {
            crate::endpoint::chosen(&state.providers, &user, adapter.as_ref(), Some(model))
                .await?
                .map_err(bad_request)?
        }
        // The user's default, unless it can't be used any more (its endpoint was deleted, or this agent doesn't
        // run on endpoints): then the agent's own.
        None => {
            let default = db::user_model(&state.db, &user).await?;
            crate::endpoint::chosen(
                &state.providers,
                &user,
                adapter.as_ref(),
                default.as_deref(),
            )
            .await?
            .unwrap_or(None)
        }
    };
    // A session on an endpoint's model needs no account of the agent's own provider.
    let on_endpoint =
        crate::endpoint::EndpointModel::parse(model.as_deref().unwrap_or_default()).is_some();
    let needed = adapter.credential();
    let (kind, account) = (needed.kind.as_str(), needed.name.as_str());
    if !on_endpoint && !state.credentials.has_default(&user, kind).await? {
        return Err(ApiError::conflict(format!(
            "add {account} in settings before starting a session"
        )));
    }
    let id = Uuid::new_v4();
    let item = match new.work_item {
        Some(item) => Some(free_item(&state, &user, item, new.grants.is_some()).await?),
        None => None,
    };
    let (grants, repo, adoptions) = match &new.grants {
        // The starting set as grants: what the user chose, checked.
        Some(wanted) => {
            if new.repo.is_some() || new.capabilities.is_some() {
                return Err(bad_request(
                    "give grants, or repo and capabilities, not both",
                ));
            }
            let mut wanted = wanted.clone();
            // A session started for an item can use its graph, at `track` unless the user chose a level.
            if let Some(item) = &item {
                let graph = item.graph_id.to_string();
                if !wanted.iter().any(|w| {
                    w.capability == capability::WORK && w.params["graph"].as_str() == Some(&graph)
                }) {
                    wanted.push(StartingGrant {
                        capability: capability::WORK.into(),
                        params: json!({"graph": graph, "level": "track"}),
                        credential: None,
                    });
                }
            }
            let starting = crate::starting::from_grants(&state, &user, &wanted, id)
                .await?
                .map_err(bad_request)?;
            (starting.grants, starting.repo, starting.adoptions)
        }
        None => {
            let repo = match &new.repo {
                Some(None) => None,
                Some(Some(wanted)) => Some(
                    crate::starting::access_by_default(&state, &user, wanted.trim())
                        .await?
                        .map_err(bad_request)?,
                ),
                None => match derive_repo(prompt, &accessible_repos(&state, &user).await?) {
                    // The App reaches it: what was listed.
                    Some(repo) if !sloppod_contracts::forge::is_hosted(&repo) => {
                        Some(crate::starting::Access { repo, token: None })
                    }
                    Some(repo) => Some(
                        crate::starting::access_by_default(&state, &user, &repo)
                            .await?
                            .map_err(bad_request)?,
                    ),
                    None => None,
                },
            };
            let offered = crate::starting::offered(&state, &user).await?;
            let grants =
                crate::starting::grants(&offered, new.capabilities.as_deref(), repo.as_ref(), id)
                    .map_err(bad_request)?;
            (grants, repo.map(|access| access.repo), Vec::new())
        }
    };
    // Its agent's own model access, which isn't on by default for every agent (codex's).
    let mut grants = grants;
    let inference = adapter.inference_capability();
    if !on_endpoint && !grants.iter().any(|g| g.capability == inference) {
        grants.push(Grant::new(&inference, json!({})));
    }
    let review = db::user_review(&state.db, &user).await?;
    let custom = new
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let title = custom
        .map(str::to_owned)
        .unwrap_or_else(|| match new.images.first() {
            // An image alone is named for the link it came from, if it did.
            Some(image) if prompt.is_empty() => {
                default_title(image.uri.as_deref().unwrap_or("Image"))
            }
            // A file alone, for the file.
            None if prompt.is_empty() => default_title(files[0]["name"].as_str().unwrap_or("File")),
            _ => default_title(prompt),
        });
    images.extend(files);
    // Added for good: a session whose pod fails to start is kept, stopped, with grants of them.
    crate::definitions::add_adopted(&state.db, &user, &adoptions)
        .await?
        .map_err(ApiError::conflict)?;
    let row = lifecycle::start_session(
        &state,
        id,
        lifecycle::NewSession {
            owner: &user,
            prompt,
            title: &title,
            custom_title: custom.is_some(),
            agent,
            model: model.as_deref(),
            review,
            repo: repo.as_deref(),
            grants: &grants,
            parent: None,
            // A session the user starts isn't a sub-session, so there's no parent's workspace to copy (#478).
            workspace_copied_from: None,
            work_item: item.as_ref().map(|item| item.id),
            run: None,
            // Its turns link to the user's request that started it.
            started_from: request.traceparent(),
            images: &images,
            uploads: &new.uploads,
            requested_at: Some(requested_at),
            tags: &new.tags,
        },
    )
    .await
    .map_err(|e| match e.downcast::<lifecycle::ClaimFailed>() {
        Ok(failed) => crate::work::api::work_error(failed.0),
        Err(e) => ApiError::from(e),
    })?;
    Ok((StatusCode::CREATED, Json(state.hub.session_api(&row).await)))
}

/// One of the user's work items, open, for a session started for it: one that's active is someone else's already.
async fn free_item(
    state: &AppState,
    user: &str,
    id: Uuid,
    grants: bool,
) -> ApiResult<crate::work::Item> {
    if !grants {
        return Err(bad_request(
            "a session for a work item gives its starting set as grants",
        ));
    }
    let item = crate::work::item(&state.db, user, id)
        .await?
        .ok_or_else(|| bad_request("that isn't one of your work items"))?;
    if item.state != "open" {
        return Err(ApiError::conflict(format!(
            "that item is {}, not open",
            item.state
        )));
    }
    Ok(item)
}

#[derive(Deserialize)]
struct Draft {
    prompt: String,
    /// The work item the session is for: what's suggested follows the item, not only the draft.
    #[serde(default)]
    work_item: Option<Uuid>,
}

/// The starting set suggested for a first message as it's written (#232): `{repo, repo_from, capabilities, offered}`.
async fn suggest_session(
    State(state): State<AppState>,
    User(user): User,
    Json(draft): Json<Draft>,
) -> ApiResult<impl IntoResponse> {
    let item = match draft.work_item {
        Some(id) => {
            let item = crate::work::item(&state.db, &user, id)
                .await?
                .ok_or_else(|| bad_request("that isn't one of your work items"))?;
            let graph = crate::work::graph_items(&state.db, &user, item.graph_id)
                .await?
                .unwrap_or_default();
            let settings = crate::autopilot::settings(&state.db, &user, item.graph_id).await?;
            let tokens = state.credentials.repository_tokens(&user).await?;
            Some(crate::starting::ForItem {
                text: crate::starting::with_item(&item, &graph),
                by_token: crate::starting::by_token(
                    settings.map(|s| s.starting_grants()).unwrap_or_default(),
                    &crate::starting::item_repos(&item, &graph),
                    &tokens,
                ),
            })
        }
        None => None,
    };
    Ok(Json(
        crate::starting::suggest(&state, &user, &draft.prompt, item.as_ref()).await?,
    ))
}

async fn delete_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    // Its sub-sessions stop with it (ADR 27), at any depth, including any restored below one already deleted. Spawning
    // waits while the root is marked and the tree listed, and refuses below a deleted session after.
    let mut pending = {
        let _tree = subsessions::lock_tree(&sloppod_base::locks::LOCKS, &state.db, id).await?;
        // Listed before the root is marked: a sub-session this release can't read fails the delete before it changes
        // anything.
        let descendants = db::descendants(&state.db, id).await?;
        db::mark_deleted(&state.db, id).await?;
        descendants
    };
    pending.push(session);
    while let Some(session) = pending.pop() {
        let id = session.id;
        // Marked first, so nothing wakes it between parking and marking.
        db::mark_deleted(&state.db, id).await?;
        if let Err(e) = park_ending_turn(&state, &session).await {
            db::restore(&state.db, id).await?;
            return Err(e);
        }
        reviews::abandon(&state, id).await?;
        state.hub.broadcast_session(id).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_deleted_sessions(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let sessions: Vec<_> = db::deleted_sessions(&state.db, &user)
        .await?
        .iter()
        .map(db::SessionRow::to_api)
        .collect();
    Ok(Json(sessions))
}

/// The owner's word that a session from before repositories were tracked has only been exposed to the ones it names
/// (`history::verify`), which opens its history to their other sessions' tools (#506).
async fn verify_history(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    if !crate::history::verify(&state.db, id).await? {
        return Err(ApiError::conflict(
            "its history isn't waiting to be verified",
        ));
    }
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Brings a deleted session back, parked; waking it is a separate step.
async fn restore_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    if !db::restore(&state.db, session.id).await? {
        return Err(ApiError::conflict("it isn't deleted, or it's being purged"));
    }
    state.hub.broadcast_session(id).await;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Parks a session for deletion, cancelling its turn first if it's in one.
async fn park_ending_turn(state: &AppState, session: &db::SessionRow) -> ApiResult<()> {
    for attempt in 0..30 {
        match lifecycle::park(state, session, "deleted").await {
            // A stopped session, e.g. one whose pod never started, has nothing to park.
            Ok(()) | Err(ParkError::Stopped) => return Ok(()),
            Err(ParkError::InTurn) => {
                if attempt == 0 {
                    state.hub.cancel(session.id, "deleting the session").await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => return Err(park_error(e)),
        }
    }
    Err(ApiError::conflict(
        "the session's turn didn't stop; try again",
    ))
}

async fn park_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    lifecycle::park(&state, &session, "user")
        .await
        .map_err(park_error)?;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// The owner restarts the agent in its running turn, as one that has gone quiet (`Session::heard_at`) and may not
/// take a cancel either.
async fn restart_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    state
        .hub
        .restart_turn(session.id, RESTARTED_BY_USER.to_owned())
        .await
        .map_err(ApiError::conflict)?;
    state
        .events
        .emit(id, crate::events::restarted("agent", "user"));
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// What an agent its owner restarted in its turn is told, so it can carry on.
const RESTARTED_BY_USER: &str = "sloppod: the user restarted you mid-turn, ending it: the running tool call and your \
    background tasks are gone; your files are intact. Check what finished, then carry on.";

async fn wake_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    wake_by_hand(&state, &session).await?;
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

/// Wakes a session as its owner asks: from the session menu, or a preview's parked page (ADR 34).
pub(crate) async fn wake_by_hand(state: &AppState, session: &db::SessionRow) -> ApiResult<()> {
    if session.deleted_at.is_some() {
        return Err(ApiError::conflict(
            "the session is deleted; restore it first",
        ));
    }
    lifecycle::wake(state, session, "the user woke it").await?;
    // Woken by hand, it stays up while it waits (#72).
    sloppod_db::waits::set_parks(&state.db, session.id, false).await?;
    Ok(())
}

/// The owner archives a session (ADR 25): it's parked, if it isn't, and archived once its pod is gone, pinned or with
/// work unpushed or not; the UI asks first in that case.
async fn archive_session(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    if session.deleted_at.is_some() {
        return Err(ApiError::conflict(
            "the session is deleted; restore it first",
        ));
    }
    if session.archived_at.is_none() {
        lifecycle::park_to_archive(&state, &session)
            .await
            .map_err(park_error)?;
        crate::waits::end_all(&state, id, "archived", "the user archived the session").await;
    }
    let session = db::get_session(&state.db, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(state.hub.session_api(&session).await))
}

#[derive(Deserialize)]
struct ReadBody {
    seq: i64,
}

/// The user's UI reports how far they've read the session (#48): the seq of the last event they scrolled past. It only
/// moves forward, so a late report from another UI can't take it back. The owner's other UIs hear of it as the
/// session's `read_seq`.
async fn set_read(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<ReadBody>,
) -> ApiResult<impl IntoResponse> {
    if body.seq < 0 {
        return Err(bad_request("seq can't be negative"));
    }
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let before = db::read_seq(&state.db, id, &user).await?;
    let seq = db::set_read_seq(&state.db, id, &user, body.seq).await?;
    if before != Some(seq) {
        state.hub.broadcast_session(id).await;
    }
    Ok(Json(json!({"seq": seq})))
}

/// The issues and pull requests the session has acted on, newest first (#205).
async fn work_done(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let proposals =
        db::list_proposals(&state.db, &user, Some(id), Some(ProposalStatus::Executed)).await?;
    let watches = db::session_pull_watches(&state.db, id).await?;
    Ok(Json(crate::work_done::work_done(&proposals, &watches)))
}

/// What the agent highlighted for the user in this session, oldest first, the ones marked seen included (#439).
async fn list_highlights(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let highlights: Vec<_> = db::list_highlights(&state.db, id)
        .await?
        .iter()
        .map(db::HighlightRow::to_api)
        .collect();
    Ok(Json(highlights))
}

/// The user marks a highlight seen: no turn starts, whatever the agent has done since, and it hears which of its
/// highlights were seen with its next turn (#462).
async fn mark_highlight_seen(
    State(state): State<AppState>,
    User(user): User,
    Path((id, highlight)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let marked = db::mark_highlight_seen(&state.db, id, highlight).await?;
    if let db::Marked::Seen(row) = &marked {
        crate::highlights::trace_closed(&state, row);
    }
    state.hub.note_highlight_seen(id, &marked).await;
    let row = marked.row().ok_or_else(not_found)?;
    let highlight = row.to_api();
    state.hub.broadcast_highlight(&highlight);
    Ok(Json(highlight))
}

#[derive(Deserialize)]
struct Snooze {
    /// Until when, as an RFC 3339 time; the UI works out what its choices mean in the user's timezone.
    until: String,
}

/// The user puts a highlight off until later (#467): it stops counting as waiting on them and comes back at its time.
/// No turn starts, and the agent is told nothing — a snooze isn't a seen, which it does hear about with its next turn
/// (#462) — and it stays the agent's to retract.
async fn snooze_highlight(
    State(state): State<AppState>,
    User(user): User,
    Path((id, highlight)): Path<(Uuid, Uuid)>,
    Json(body): Json<Snooze>,
) -> ApiResult<impl IntoResponse> {
    db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let until = chrono::DateTime::parse_from_rfc3339(&body.until)
        .map_err(|_| bad_request("until must be an RFC 3339 time"))?
        .with_timezone(&chrono::Utc);
    let row = db::snooze_highlight(&state.db, id, highlight, until)
        .await?
        .ok_or_else(not_found)?;
    let highlight = row.to_api();
    state.hub.broadcast_highlight(&highlight);
    Ok(Json(highlight))
}

#[derive(Deserialize)]
struct BundleQuery {
    message: Option<String>,
    before: Option<String>,
}

/// A debug bundle for one of the session's turns (#378), as a file to download.
async fn debug_bundle(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Query(query): Query<BundleQuery>,
) -> ApiResult<impl IntoResponse> {
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let turn = match (query.message, query.before) {
        (Some(message), None) => debug_bundle::Turn::Started(message),
        (None, Some(before)) => debug_bundle::Turn::Before(before),
        (None, None) => debug_bundle::Turn::Latest,
        (Some(_), Some(_)) => return Err(bad_request("give `message` or `before`, not both")),
    };
    let bundle = debug_bundle::load(&state, &session, &turn)
        .await?
        .ok_or_else(not_found)?;
    let disposition = format!(
        "attachment; filename=\"{}\"",
        debug_bundle::file_name(id, bundle["turn"].as_str().unwrap_or_default())
    );
    Ok((
        [(axum::http::header::CONTENT_DISPOSITION, disposition)],
        Json(bundle),
    ))
}

/// The capabilities the user defined themselves (ADR 2): so far, MCP servers.
async fn list_definitions(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let definitions = crate::definitions::list(&state.db, &user).await?;
    Ok(Json(
        crate::definitions::shown(&state.sources, definitions).await,
    ))
}

async fn create_definition(
    State(state): State<AppState>,
    User(user): User,
    Json(new): Json<crate::definitions::NewDefinition>,
) -> ApiResult<impl IntoResponse> {
    if let Some(why) = crate::definitions::invalid(&new) {
        return Err(bad_request(why));
    }
    if let Some(why) = state.reach.refuses(&new.mcp_url).await {
        return Err(bad_request(why));
    }
    if let Some(credential) = new.credential_id
        && state.credentials.token(&user, credential).await?.is_none()
    {
        return Err(bad_request(
            "credential_id isn't one of your token credentials",
        ));
    }
    let definition = crate::definitions::create(&state.db, &user, &new)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(format!("you have a capability called {} already", new.name))
        })?;
    Ok((StatusCode::CREATED, Json(definition)))
}

/// The MCP servers the definition sources offer (#405), the same for every user.
async fn list_offered(
    State(state): State<AppState>,
    User(_): User,
) -> ApiResult<impl IntoResponse> {
    let offered: Vec<_> = state
        .sources
        .offered()
        .await
        .into_iter()
        .map(crate::sources::shown)
        .collect();
    Ok(Json(offered))
}

/// What the deployment offers of `kube` for the grants list to offer (ADR 2); `null` where it's off.
async fn kube_offer(State(state): State<AppState>, User(_): User) -> ApiResult<impl IntoResponse> {
    Ok(Json(state.kube_access.offer().await?))
}

/// What the deployment offers of `namespace` (ADR 13, 2026-12-22): the quota a grant gets by default and the most it
/// may ask for; `null` where it's off.
async fn namespace_offer(
    State(state): State<AppState>,
    User(_): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(state.kube_access.settings.own.as_ref().map(
        |own| serde_json::json!({"default": own.default.to_json(), "max": own.max.to_json()}),
    )))
}

/// A `kube` grant checked as granting it would, without making it: what it reaches, whether it writes, and its
/// warnings, for the grants list to show before the owner grants it.
async fn kube_check(
    State(state): State<AppState>,
    User(_): User,
    Json(params): Json<serde_json::Value>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        state
            .kube_access
            .preview(&params)
            .await
            .map_err(bad_request)?,
    ))
}

/// Adds an offered server as the caller's own definition, following its source.
async fn add_offered(
    State(state): State<AppState>,
    User(user): User,
    Json(add): Json<sloppod_protocol::api::AddOfferedServer>,
) -> ApiResult<impl IntoResponse> {
    let credential = match add.credential_id {
        None => None,
        Some(id) => {
            let row = state
                .credentials
                .owned(&user, crate::credentials::TOKEN, &id.to_string())
                .await?
                .ok_or_else(|| bad_request("credential_id isn't one of your token credentials"))?;
            Some(row.config("header").map(str::to_owned))
        }
    };
    let result = crate::definitions::add_offered(
        &state.db,
        &state.sources,
        &user,
        &add,
        credential.as_ref().map(Option::as_deref),
    )
    .await?;
    let definition = added(result, &add.name, &add.reference)?;
    Ok((StatusCode::CREATED, Json(definition)))
}

/// The definition an offered server was added as, or why it wasn't.
fn added(
    result: crate::definitions::Added,
    name: &str,
    reference: &str,
) -> ApiResult<crate::definitions::Definition> {
    match result {
        crate::definitions::Added::Done(definition) => Ok(definition),
        refused => Err(refusal(refused, name, reference)),
    }
}

async fn update_definition(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(update): Json<sloppod_protocol::api::DefinitionUpdate>,
) -> ApiResult<impl IntoResponse> {
    if let Some(url) = &update.mcp_url
        && let Some(why) = state.reach.refuses(url).await
    {
        return Err(bad_request(why));
    }
    if let Some(Some(credential)) = update.credential_id
        && !credential_fits(&state, &user, id, credential).await?
    {
        return Err(bad_request(
            "credential_id isn't one of your token credentials, or this capability's sign-in",
        ));
    }
    use crate::definitions::Updated;
    match crate::definitions::update(&state.db, &user, id, &update).await? {
        Updated::Done(definition) => {
            let shown = crate::definitions::shown(&state.sources, vec![definition]).await;
            Ok(Json(shown.into_iter().next()))
        }
        Updated::Missing => Err(not_found()),
        Updated::Sourced => Err(ApiError::conflict(
            "its URL is its source's: it's served wherever that says",
        )),
        Updated::Invalid(why) => Err(bad_request(why)),
    }
}

/// Whether a definition may name `credential`: one of the owner's `token` credentials, or its own sign-in.
async fn credential_fits(
    state: &AppState,
    user: &str,
    definition: Uuid,
    credential: Uuid,
) -> ApiResult<bool> {
    Ok(match state.credentials.get(user, credential).await? {
        Some(row) if row.kind == crate::credentials::TOKEN => true,
        Some(row) if row.kind == crate::credentials::OAUTH => {
            crate::credentials::oauth_flow(&row).is_some_and(|flow| flow.definition == definition)
        }
        _ => false,
    })
}

async fn delete_definition(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    // Held first, so a sign-in finishing now has either kept its credential already, read here, or waits and finds the
    // definition gone.
    let mut tx = state.db.begin().await?;
    if crate::definitions::lock(&mut tx, &user, id)
        .await?
        .is_none()
    {
        return Err(not_found());
    }
    let sign_in = state.credentials.oauth_of_in(&mut *tx, &user, id).await?;
    let deleted = crate::definitions::delete(&mut *tx, &user, id).await?;
    tx.commit().await?;
    if deleted {
        // Its sign-in is for its server alone, so it goes with it.
        if let Some(row) = sign_in {
            state.credentials.revoke(&state.reach, &row).await;
            state.credentials.delete(&user, row.id).await?;
        }
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(not_found())
    }
}

async fn list_credentials(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let credentials: Vec<_> = state
        .credentials
        .list(&user)
        .await?
        .iter()
        .map(|c| c.to_api())
        .collect();
    Ok(Json(credentials))
}

async fn create_credential(
    State(state): State<AppState>,
    User(user): User,
    Json(new): Json<NewCredential>,
) -> ApiResult<impl IntoResponse> {
    match state.credentials.create(&user, new).await? {
        Ok(row) => {
            // A ChatGPT login's limits are read now, rather than at the next round, so its meter shows at once.
            if row.kind == crate::credentials::CHATGPT {
                let (state, login) = (state.clone(), row.clone());
                tokio::spawn(async move { quota::read_chatgpt_login(&state, &login).await });
            }
            Ok((StatusCode::CREATED, Json(row.to_api())))
        }
        Err(invalid) => Err(bad_request(invalid.0)),
    }
}

async fn list_quotas(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        quota::list(&state.db, &user, chrono::Utc::now()).await?,
    ))
}

/// What the user's sessions on endpoint models have spent (#461).
async fn get_spend(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(crate::spend::list(&state.db, &user).await?))
}

async fn list_standing_approvals(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let rows = db::standing_approvals(&state.db, &user).await?;
    Ok(Json(rows.iter().map(|r| r.to_api()).collect::<Vec<_>>()))
}

async fn create_standing_approval(
    State(state): State<AppState>,
    User(user): User,
    Json(new): Json<NewStandingApproval>,
) -> ApiResult<impl IntoResponse> {
    let Some(kind) = state.proposals.get(&new.kind) else {
        return Err(bad_request(format!("unknown proposal kind {}", new.kind)));
    };
    if !kind.standing_approvable() {
        return Err(bad_request(format!(
            "{} proposals always wait for a person to decide them",
            new.kind
        )));
    }
    let target = new
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    kind.standing_target(target).map_err(|e| bad_request(e.0))?;
    // Each session's autonomy is its own call, so a standing approval covers one session.
    let Some(session) = new.session_id else {
        return Err(bad_request(
            "a standing approval is for one session; give its session_id",
        ));
    };
    if db::owned_session(&state.db, session, &user)
        .await?
        .is_none()
    {
        return Err(bad_request("unknown session"));
    }
    // Only edits that make sense for every matching proposal; per-proposal edits stay with a human.
    let edits = new.edits.unwrap_or_else(|| json!({}));
    let Some(fields) = edits.as_object() else {
        return Err(bad_request("edits must be an object"));
    };
    if fields
        .iter()
        .any(|(k, v)| k != "auto_merge" || !v.is_boolean())
    {
        return Err(bad_request(
            "the only edit a standing approval can make is auto_merge: true or false",
        ));
    }
    let expires_at = match new.expires_at.as_deref() {
        Some(at) => Some(
            chrono::DateTime::parse_from_rfc3339(at)
                .map_err(|_| bad_request("expires_at must be an RFC 3339 time"))?
                .with_timezone(&chrono::Utc),
        ),
        None => None,
    };
    let excluded_paths =
        crate::proposals::clean_excluded_paths(&new.excluded_paths).map_err(bad_request)?;
    let row = db::insert_standing_approval(
        &state.db,
        db::NewStandingApproval {
            owner: &user,
            kind: &new.kind,
            target,
            session_id: new.session_id,
            edits: &edits,
            expires_at,
            excluded_paths: &excluded_paths,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(row.to_api())))
}

async fn revoke_standing_approval(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    if db::revoke_standing_approval(&state.db, &user, id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(not_found())
    }
}

/// The hosts the user's sessions reach directly besides their grants (#95): the built-in package hosts, which
/// sessions with `packages` reach, and the user's own, which all their sessions reach.
async fn list_hosts(
    State(state): State<AppState>,
    User(user): User,
) -> ApiResult<impl IntoResponse> {
    let own = db::owner_hosts(&state.db, &user).await?;
    Ok(Json(json!({
        "packages": &*sloppod_observe::config::PACKAGE_HOSTS,
        "own": own,
    })))
}

#[derive(serde::Deserialize)]
struct NewHost {
    host: String,
}

/// Adds a host all the user's sessions reach directly; their egress follows at once.
async fn add_host(
    State(state): State<AppState>,
    User(user): User,
    Json(body): Json<NewHost>,
) -> ApiResult<impl IntoResponse> {
    let host = crate::grants::direct_host(&body.host, &lifecycle::reserved_hosts(&state))
        .map_err(bad_request)?;
    if !db::add_owner_host(&state.db, &user, &host, None).await? {
        return Err(ApiError::conflict(format!(
            "your sessions reach {host} already"
        )));
    }
    lifecycle::owner_hosts_changed(&state, &user);
    Ok((
        StatusCode::CREATED,
        Json(db::owner_hosts(&state.db, &user).await?),
    ))
}

/// Removes one of the user's hosts; their sessions' egress follows at once, and a session that reaches it by a grant
/// of its own keeps it.
async fn remove_host(
    State(state): State<AppState>,
    User(user): User,
    Path(host): Path<String>,
) -> ApiResult<impl IntoResponse> {
    if !db::remove_owner_host(&state.db, &user, &host.to_ascii_lowercase()).await? {
        return Err(not_found());
    }
    lifecycle::owner_hosts_changed(&state, &user);
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_credential(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    // A sign-in is revoked where its authorization server says how, before it's forgotten (ADR 21, 2026-12-08).
    if let Some(row) = state.credentials.oauth(&user, id).await? {
        state.credentials.revoke(&state.reach, &row).await;
    }
    if state.credentials.delete(&user, id).await? {
        // Its quota goes with it, from the meters too.
        state.quotas.send(&user, id, None);
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(not_found())
    }
}

async fn default_credential(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let row = state
        .credentials
        .set_default(&user, id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(row.to_api()))
}

#[derive(Deserialize)]
struct Refresh {
    /// The repositories a Forgejo token is for, a list or one string, when they aren't the ones named before.
    #[serde(default)]
    repositories: Option<serde_json::Value>,
}

/// Reads again from its forge what one of the user's GitHub or Forgejo tokens reaches, keeping the credential, so a
/// repository it was given since can be granted with it.
async fn refresh_credential(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    body: Option<Json<Refresh>>,
) -> ApiResult<impl IntoResponse> {
    let repositories = body.and_then(|Json(body)| body.repositories);
    match state
        .credentials
        .refresh_repository_token(&user, id, repositories)
        .await?
    {
        Some(Ok(row)) => Ok(Json(row.to_api())),
        Some(Err(invalid)) => Err(bad_request(invalid.0)),
        None => Err(not_found()),
    }
}

/// Uses one of the resets of its limits one of the user's ChatGPT logins holds, as they confirmed in the UI. Only the
/// login's owner may: nothing gives an agent or autopilot this, since a used reset can't be got back.
async fn use_reset(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<sloppod_protocol::api::UseReset>,
) -> ApiResult<impl IntoResponse> {
    let Some(login) = state.credentials.get(&user, id).await? else {
        return Err(not_found());
    };
    match quota::use_reset(&state, &login, &body).await {
        Ok(used) => Ok(Json(used)),
        Err(e @ (quota::NotUsed::NotChatGpt | quota::NotUsed::Invalid(_))) => {
            Err(bad_request(e.to_string()))
        }
        // ChatGPT said no before any try went unanswered: none was used.
        Err(quota::NotUsed::Provider(sloppod_accounts::resets::UseFailed::Rejected(why))) => {
            Err(ApiError::conflict(why))
        }
        Err(quota::NotUsed::Provider(sloppod_accounts::resets::UseFailed::Uncertain(why))) => {
            Err(ApiError::upstream(format!(
                "{why}; whether a reset was used isn't known, so try again: the same request uses at most one"
            )))
        }
        Err(quota::NotUsed::Other(e)) => Err(e.into()),
    }
}

#[derive(Deserialize)]
struct NewSecret {
    secret: String,
    /// Replace a ChatGPT login with one for another account, which is otherwise refused.
    #[serde(default)]
    other_account: bool,
    /// The repositories a Forgejo token is for, a list or one string, when they aren't the ones named before.
    #[serde(default)]
    repositories: Option<serde_json::Value>,
}

/// Gives one of the user's credentials a new secret in place, e.g. signing in again to an account its provider
/// refused, so the grants naming it keep it.
async fn replace_secret(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<NewSecret>,
) -> ApiResult<impl IntoResponse> {
    match state
        .credentials
        .replace_secret(
            &user,
            id,
            &body.secret,
            body.other_account,
            body.repositories,
        )
        .await?
    {
        Some(Ok(row)) => {
            if row.kind == crate::credentials::CHATGPT {
                let (state, login) = (state.clone(), row.clone());
                tokio::spawn(async move { quota::read_chatgpt_login(&state, &login).await });
            }
            Ok(Json(row.to_api()))
        }
        Some(Err(crate::credentials::NotReplaced::Invalid(invalid))) => Err(bad_request(invalid.0)),
        Some(Err(crate::credentials::NotReplaced::OtherAccount(why))) => {
            Err(ApiError::conflict(why))
        }
        None => Err(not_found()),
    }
}

#[derive(Deserialize)]
struct WebhookSecret {
    secret: Option<String>,
}

/// Sets or clears a GitHub App's webhook secret (#204).
async fn set_webhook_secret(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<WebhookSecret>,
) -> ApiResult<impl IntoResponse> {
    match state
        .credentials
        .set_webhook_secret(&user, id, body.secret.as_deref())
        .await?
    {
        Ok(Some(row)) => Ok(Json(row.to_api())),
        Ok(None) => Err(not_found()),
        Err(invalid) => Err(bad_request(invalid.0)),
    }
}

#[derive(Deserialize)]
struct ProposalFilter {
    session: Option<Uuid>,
    status: Option<String>,
}

async fn list_proposals(
    State(state): State<AppState>,
    User(user): User,
    Query(filter): Query<ProposalFilter>,
) -> ApiResult<impl IntoResponse> {
    let status = filter
        .status
        .as_deref()
        .map(str::parse::<ProposalStatus>)
        .transpose()
        .map_err(bad_request)?;
    let proposals: Vec<_> = db::list_proposals(&state.db, &user, filter.session, status)
        .await?
        .iter()
        .map(|p| state.proposals.summarized(p.to_api()))
        .collect();
    Ok(Json(proposals))
}

async fn get_proposal(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        proposals::detail(&state, id, &user)
            .await?
            .ok_or_else(not_found)?,
    ))
}

async fn list_reviews(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    proposals::owned_proposal(&state, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let reviews: Vec<_> = db::reviews(&state.db, id)
        .await?
        .iter()
        .map(db::ReviewRow::to_api)
        .collect();
    Ok(Json(reviews))
}

/// `seen`: the proposal's `version` as the user saw it, so an approval applies only to that.
#[derive(Deserialize)]
struct Approval {
    seen: Option<String>,
}

async fn approve(
    State(state): State<AppState>,
    User(user): User,
    request: crate::traces::Request,
    Path(id): Path<Uuid>,
    Query(approval): Query<Approval>,
    body: Option<Json<serde_json::Value>>,
) -> ApiResult<impl IntoResponse> {
    if approval.seen.is_none()
        && let Some(row) = proposals::owned_proposal(&state, id, &user).await?
        && proposals::follows_its_branch(&state, &row)
    {
        return Err(bad_request(
            "approving a proposal of a branch needs `seen`, the `version` you looked at: it follows its branch while it \
             waits, so without it the approval could apply to commits you haven't seen",
        ));
    }
    let verdict = Verdict::Approve {
        edits: body.map(|Json(edits)| edits).unwrap_or_default(),
        seen: approval.seen,
    };
    match proposals::decide(&state, id, verdict, &user, &user, request.context()).await {
        Ok(Some(proposal)) => Ok(Json(state.proposals.summarized(proposal))),
        Ok(None) => Err(not_found()),
        Err(e) => Err(decide_error(e)),
    }
}

/// `seen`: the `version` whose diff the decision's line comments are on, which they need.
async fn reject(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Query(approval): Query<Approval>,
    body: Option<Json<Decision>>,
) -> ApiResult<impl IntoResponse> {
    let decision = body.map(|Json(d)| d).unwrap_or_default();
    match proposals::decide(
        &state,
        id,
        Verdict::Reject {
            reason: decision.reason,
            comments: decision.comments,
            seen: approval.seen,
        },
        &user,
        &user,
        None,
    )
    .await
    {
        Ok(Some(proposal)) => Ok(Json(state.proposals.summarized(proposal))),
        Ok(None) => Err(not_found()),
        Err(e) => Err(decide_error(e)),
    }
}

async fn list_change_requests(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    proposals::owned_proposal(&state, id, &user)
        .await?
        .ok_or_else(not_found)?;
    let requests: Vec<_> = db::change_requests(&state.db, id)
        .await?
        .iter()
        .map(db::ChangeRequestRow::to_api)
        .collect();
    Ok(Json(requests))
}
#[cfg(test)]
mod tests {
    use sloppod_base::api_error::ErrorKind;

    use super::*;

    #[test]
    fn parking_conflicts_are_409s() {
        assert_eq!(park_error(ParkError::InTurn).kind, ErrorKind::Conflict);
        assert_eq!(park_error(ParkError::Stopped).kind, ErrorKind::Conflict);
        assert_eq!(park_error(ParkError::Woke).kind, ErrorKind::Conflict);
        assert_eq!(
            park_error(ParkError::Failed(anyhow::anyhow!("no"))).kind,
            ErrorKind::Internal
        );
    }

    #[test]
    fn decisions_fail_by_whose_fault_it_is() {
        assert_eq!(
            decide_error(DecideError::Invalid("bad edit".into())).kind,
            ErrorKind::Invalid
        );
        assert_eq!(decide_error(DecideError::Decided).kind, ErrorKind::Conflict);
        assert_eq!(
            decide_error(DecideError::Failed(anyhow::anyhow!("db down"))).kind,
            ErrorKind::Internal
        );
    }

    fn repos() -> Vec<String> {
        [
            "bo0tzz/sloppod",
            "bo0tzz/memini",
            "immich-app/immich",
            "bo0tzz/immich",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn lists_offered_models_flat() {
        let state = json!({"configOptions": [
            {"id": "mode", "options": [{"value": "auto", "name": "Auto"}]},
            {"id": "model", "options": [
                {"value": "default", "name": "Default"},
                {"group": "more", "name": "More", "options": [{"value": "claude-haiku-5-5", "name": "Haiku"}]},
            ]},
        ]});
        assert_eq!(
            offered_models(&state),
            vec![
                json!({"value": "default", "name": "Default"}),
                json!({"value": "claude-haiku-5-5", "name": "Haiku"}),
            ]
        );
        assert!(offered_models(&json!({})).is_empty());
    }

    #[test]
    fn derives_the_repository_from_the_first_message() {
        let repos = repos();
        let derive = |p: &str| derive_repo(p, &repos);
        assert_eq!(
            derive("In sloppod, make the UI start sessions from a message."),
            Some("bo0tzz/sloppod".into())
        );
        assert_eq!(
            derive("Fix the flaky test in immich-app/immich."),
            Some("immich-app/immich".into())
        );
        assert_eq!(
            derive("see https://github.com/bo0tzz/memini/pull/3"),
            Some("bo0tzz/memini".into())
        );
        // Two repositories are called immich, so the bare name is ambiguous.
        assert_eq!(derive("Look at immich's release process"), None);
        assert_eq!(derive("What's the weather like?"), None);
        assert_eq!(derive("Explain memoization to me"), None);
    }
}
