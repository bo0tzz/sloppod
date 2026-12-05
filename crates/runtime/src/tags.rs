//! Tags, labels to find sessions by (ADR 31), and their REST API (`docs/api.md`, "Tags"). A tag is its owner's, and
//! may have rules: repository patterns that tag a session when it's granted a repository they match. Applying them is
//! the database's (`tag_session_repo` in migration 0049), from the trigger that records each repository a session is
//! granted, so no way of granting one can miss it.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::db;
use crate::users::User;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Tag {
    pub id: Uuid,
    pub name: String,
    pub rules: Vec<String>,
    /// How many of the owner's sessions carry it, deleted ones left out.
    pub sessions: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum TagError {
    NotFound,
    Invalid(String),
    Conflict(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for TagError {
    fn from(e: sqlx::Error) -> Self {
        TagError::Db(e)
    }
}

impl From<TagError> for ApiError {
    fn from(e: TagError) -> Self {
        match e {
            TagError::NotFound => not_found(),
            TagError::Invalid(message) => bad_request(message),
            TagError::Conflict(message) => ApiError(StatusCode::CONFLICT, message),
            TagError::Db(e) => e.into(),
        }
    }
}

pub type TagResult<T> = Result<T, TagError>;

/// As long as the longest repository name, owner included, since a repository no rule matches names a tag.
const MAX_NAME: usize = 140;
const MAX_RULES: usize = 50;

/// A tag's name, trimmed: 1 to 140 characters, none of them control characters.
fn check_name(name: &str) -> TagResult<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(TagError::Invalid(format!(
            "a tag's name is 1 to {MAX_NAME} characters, without control characters"
        )));
    }
    Ok(name)
}

/// Whether `rule` is a repository pattern: `owner/name` in the characters GitHub allows, where `*` stands for any run
/// of characters, e.g. `immich-app/*`.
fn is_rule(rule: &str) -> bool {
    let Some((owner, name)) = rule.split_once('/') else {
        return false;
    };
    let part = |p: &str, allowed: fn(char) -> bool| {
        (1..=100).contains(&p.len()) && p.chars().all(|c| c == '*' || allowed(c))
    };
    part(owner, |c| c.is_ascii_alphanumeric() || c == '-')
        && part(name, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
        })
}

/// Rules as they're stored: trimmed, lowercase (repository names are case-insensitive), each once.
fn check_rules(rules: &[String]) -> TagResult<Vec<String>> {
    if rules.len() > MAX_RULES {
        return Err(TagError::Invalid(format!(
            "a tag has at most {MAX_RULES} rules"
        )));
    }
    let mut checked: Vec<String> = Vec::new();
    for rule in rules {
        let rule = rule.trim().to_ascii_lowercase();
        if !is_rule(&rule) {
            return Err(TagError::Invalid(format!(
                "{rule:?} isn't a repository pattern: owner/name, with * for any run of characters"
            )));
        }
        if !checked.contains(&rule) {
            checked.push(rule);
        }
    }
    Ok(checked)
}

fn name_taken(name: &str) -> TagError {
    TagError::Conflict(format!("you have a tag called {name} already"))
}

/// Whether `e` is the owner's tag names' uniqueness refusing a second one.
fn is_name_taken(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|e| e.constraint())
        .is_some_and(|c| c == "tags_by_name")
}

const TAG_COLUMNS: &str = "t.id, t.name, t.rules, t.created_at, \
     (select count(*) from session_tags st join sessions s on s.id = st.session_id \
      where st.tag_id = t.id and s.deleted_at is null) as sessions";

/// The owner's tags, by name.
pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.owner = $1 order by lower(t.name)"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn owned(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.id = $1 and t.owner = $2"
    )))
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await
}

/// The owner's tag called `name`, without regard to case.
async fn named(
    db: impl sqlx::PgExecutor<'_>,
    owner: &str,
    name: &str,
) -> sqlx::Result<Option<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.owner = $1 and lower(t.name) = lower($2)"
    )))
    .bind(owner)
    .bind(name.trim())
    .fetch_optional(db)
    .await
}

/// What the agent's tag tools say when `name` isn't one of the owner's tags: the tags it can choose among.
async fn unknown(db: &PgPool, owner: &str, name: &str) -> String {
    let tags: Vec<String> = match list(db, owner).await {
        Ok(tags) => tags.into_iter().map(|t| t.name).collect(),
        Err(e) => return e.to_string(),
    };
    let choices = if tags.is_empty() {
        "the owner has no tags".to_owned()
    } else {
        format!("the owner's tags are: {}", tags.join(", "))
    };
    format!(
        "{:?} isn't one of the owner's tags, and you can't create tags; {choices}",
        name.trim()
    )
}

/// The agent tags its own session with one of its owner's tags (`add_tag`). It can't create tags, and every tag is a
/// label until tags carry instructions (ADR 31); adding one that does will be a proposal instead.
pub async fn agent_add(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
) -> Result<String, String> {
    // Under the owner's lock, like every change that races a merge or delete of the tag.
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    lock(&mut tx, owner).await.map_err(|e| e.to_string())?;
    let Some(tag) = named(&mut *tx, owner, name)
        .await
        .map_err(|e| e.to_string())?
    else {
        drop(tx);
        return Err(unknown(db, owner, name).await);
    };
    let added = sqlx::query(
        "insert into session_tags (session_id, tag_id) values ($1, $2) on conflict do nothing",
    )
    .bind(session)
    .bind(tag.id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected()
        > 0;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(if added {
        format!("The session is tagged {}.", tag.name)
    } else {
        format!("The session already has the tag {}.", tag.name)
    })
}

/// The agent takes one of its owner's tags off its own session (`remove_tag`).
pub async fn agent_remove(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
) -> Result<String, String> {
    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    lock(&mut tx, owner).await.map_err(|e| e.to_string())?;
    let Some(tag) = named(&mut *tx, owner, name)
        .await
        .map_err(|e| e.to_string())?
    else {
        drop(tx);
        return Err(unknown(db, owner, name).await);
    };
    let removed = sqlx::query("delete from session_tags where session_id = $1 and tag_id = $2")
        .bind(session)
        .bind(tag.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected()
        > 0;
    tx.commit().await.map_err(|e| e.to_string())?;
    if removed {
        Ok(format!("The tag {} is off the session.", tag.name))
    } else {
        Err(format!("The session doesn't have the tag {}.", tag.name))
    }
}

async fn fetch(db: &PgPool, owner: &str, id: Uuid) -> TagResult<Tag> {
    owned(db, owner, id).await?.ok_or(TagError::NotFound)
}

pub async fn create(db: &PgPool, owner: &str, name: &str, rules: &[String]) -> TagResult<Tag> {
    let name = check_name(name)?;
    let rules = check_rules(rules)?;
    let id = Uuid::now_v7();
    sqlx::query("insert into tags (id, owner, name, rules) values ($1, $2, $3, $4)")
        .bind(id)
        .bind(owner)
        .bind(name)
        .bind(&rules)
        .execute(db)
        .await
        .map_err(|e| {
            if is_name_taken(&e) {
                name_taken(name)
            } else {
                e.into()
            }
        })?;
    fetch(db, owner, id).await
}

/// The sessions a tag is on, whose tags change with it.
/// Takes the owner's tag lock until the transaction ends (`lock_tags`, migration 0049). Every change that puts tags on
/// sessions or takes tags away holds it, the database's own tagging included, so a merge or delete can't run between
/// another change's reading a tag and its tagging a session with it.
async fn lock(tx: &mut sqlx::PgConnection, owner: &str) -> sqlx::Result<()> {
    sqlx::query("select lock_tags($1)")
        .bind(owner)
        .execute(tx)
        .await
        .map(|_| ())
}

async fn tagged(db: impl sqlx::PgExecutor<'_>, id: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("select session_id from session_tags where tag_id = $1")
        .bind(id)
        .fetch_all(db)
        .await
}

/// Renames a tag or replaces its rules; returns it with the sessions it's on. New rules apply from the next repository
/// a session is granted: they don't tag sessions that hold a matching one already.
pub async fn edit(
    db: &PgPool,
    owner: &str,
    id: Uuid,
    name: Option<&str>,
    rules: Option<&[String]>,
) -> TagResult<(Tag, Vec<Uuid>)> {
    let name = name.map(check_name).transpose()?;
    let rules = rules.map(check_rules).transpose()?;
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let updated = sqlx::query(
        "update tags set name = coalesce($3, name), rules = coalesce($4, rules) where id = $1 and owner = $2",
    )
    .bind(id)
    .bind(owner)
    .bind(name)
    .bind(rules)
    .execute(&mut *tx)
    .await
    .map_err(|e| match name {
        Some(name) if is_name_taken(&e) => name_taken(name),
        _ => e.into(),
    })?;
    if updated.rows_affected() == 0 {
        return Err(TagError::NotFound);
    }
    let sessions = tagged(&mut *tx, id).await?;
    tx.commit().await?;
    Ok((fetch(db, owner, id).await?, sessions))
}

/// Deletes a tag, taking it off every session; returns the sessions it was on.
pub async fn remove(db: &PgPool, owner: &str, id: Uuid) -> TagResult<Vec<Uuid>> {
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let sessions = tagged(&mut *tx, id).await?;
    let deleted = sqlx::query("delete from tags where id = $1 and owner = $2")
        .bind(id)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(TagError::NotFound);
    }
    tx.commit().await?;
    Ok(sessions)
}

/// Merges tag `from` into `into`: `into` gains its sessions and rules, and `from` goes. Returns `into` and the sessions
/// `from` was on.
pub async fn merge(
    db: &PgPool,
    owner: &str,
    from: Uuid,
    into: Uuid,
) -> TagResult<(Tag, Vec<Uuid>)> {
    if from == into {
        return Err(TagError::Invalid(
            "a tag can't be merged into itself".into(),
        ));
    }
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let owned: i64 =
        sqlx::query_scalar("select count(*) from tags where id = any($1) and owner = $2")
            .bind([from, into])
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
    if owned != 2 {
        return Err(TagError::NotFound);
    }
    let sessions = tagged(&mut *tx, from).await?;
    sqlx::query(
        "insert into session_tags (session_id, tag_id, added_at) \
         select session_id, $2, added_at from session_tags where tag_id = $1 on conflict do nothing",
    )
    .bind(from)
    .bind(into)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update tags set rules = array(select distinct unnest(rules || (select rules from tags where id = $1)) order by 1) \
         where id = $2",
    )
    .bind(from)
    .bind(into)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from tags where id = $1")
        .bind(from)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((fetch(db, owner, into).await?, sessions))
}

/// Puts the owner's tag called `name` on one of their sessions, making the tag if they have none by that name. A no-op
/// if the session has it.
pub async fn add_to_session(db: &PgPool, owner: &str, session: Uuid, name: &str) -> TagResult<Tag> {
    let name = check_name(name)?;
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into tags (id, owner, name) values ($1, $2, $3) \
         on conflict (owner, lower(name)) do update set name = tags.name returning id",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "insert into session_tags (session_id, tag_id) values ($1, $2) on conflict do nothing",
    )
    .bind(session)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    fetch(db, owner, id).await
}

/// Takes a tag off a session; says whether it was on it. A rule that put it there doesn't put it back for the same
/// repository.
pub async fn remove_from_session(db: &PgPool, session: Uuid, tag: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("delete from session_tags where session_id = $1 and tag_id = $2")
            .bind(session)
            .bind(tag)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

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
}

#[derive(Deserialize)]
struct TagEdit {
    name: Option<String>,
    rules: Option<Vec<String>>,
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
    let tag = create(&state.db, &user, &new.name, &new.rules).await?;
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

#[cfg(test)]
mod tests;
