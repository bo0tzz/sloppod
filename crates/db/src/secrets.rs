//! Secrets an agent asked for with `request_secret` (ADR 36): kept until the user seals or declines them or the agent
//! takes them back, and a sealed file until the session's pod has written it. Nothing here is a secret's value.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
pub struct SecretRequestRow {
    pub id: Uuid,
    pub session_id: Uuid,
    pub sealer: String,
    pub repo: String,
    pub path: String,
    pub format: String,
    pub template: String,
    pub fields: Value,
    pub keys: Value,
    pub state: String,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub sealed: Option<String>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub delivery_error: Option<String>,
    pub replaced: Option<bool>,
}

const COLUMNS: &str = "id, session_id, sealer, repo, path, format, template, fields, keys, state, reason, \
     created_at, closed_at, sealed, delivered_at, delivery_error, replaced";

impl SecretRequestRow {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    pub fn to_api(&self) -> sloppod_protocol::api::SecretRequest {
        sloppod_protocol::api::SecretRequest {
            id: self.id,
            session_id: self.session_id,
            sealer: self.sealer.clone(),
            repo: self.repo.clone(),
            path: self.path.clone(),
            format: self.format.clone(),
            template: self.template.clone(),
            fields: serde_json::from_value(self.fields.clone()).unwrap_or_default(),
            keys: serde_json::from_value(self.keys.clone()).unwrap_or_else(|_| {
                sloppod_contracts::sealer::SealingKeys {
                    keys: Vec::new(),
                    source: sloppod_contracts::sealer::KeySource {
                        description: String::new(),
                        url: None,
                        commit: None,
                    },
                    settings: Value::Null,
                }
            }),
            state: self.state.clone(),
            reason: self.reason.clone(),
            created_at: self.created_at.to_rfc3339(),
            closed_at: self.closed_at.map(|at| at.to_rfc3339()),
            delivered_at: self.delivered_at.map(|at| at.to_rfc3339()),
            delivery_error: self.delivery_error.clone(),
        }
    }
}

/// What the agent asked for, as the tool checked it.
pub struct NewSecretRequest<'a> {
    pub session: Uuid,
    pub sealer: &'a str,
    pub repo: &'a str,
    pub path: &'a str,
    pub format: &'a str,
    pub template: &'a str,
    pub fields: Value,
    pub keys: Value,
}

pub async fn insert(db: &PgPool, request: NewSecretRequest<'_>) -> sqlx::Result<SecretRequestRow> {
    sqlx::query_as(AssertSqlSafe(format!(
        "insert into secret_requests (id, session_id, sealer, repo, path, format, template, fields, keys) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9) returning {COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(request.session)
    .bind(request.sealer)
    .bind(request.repo)
    .bind(request.path)
    .bind(request.format)
    .bind(request.template)
    .bind(request.fields)
    .bind(request.keys)
    .fetch_one(db)
    .await
}

/// A session's secret requests, oldest first, closed ones included.
pub async fn list(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from secret_requests where session_id = $1 order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

pub async fn get(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from secret_requests where session_id = $1 and id = $2"
    )))
    .bind(session)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// How many of the session's secret requests wait on the user.
pub async fn open_count(db: &PgPool, session: Uuid) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(
        "select count(*) from secret_requests where session_id = $1 and state = 'open'",
    )
    .bind(session)
    .fetch_one(db)
    .await?;
    Ok(count as usize)
}

/// Closes an open request as `state` (`declined` or `withdrawn`), with the reason; none if it isn't open.
pub async fn close(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    state: &str,
    reason: &str,
) -> sqlx::Result<Option<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update secret_requests set state = $3, reason = $4, closed_at = now() \
         where session_id = $1 and id = $2 and state = 'open' returning {COLUMNS}"
    )))
    .bind(session)
    .bind(id)
    .bind(state)
    .bind(reason)
    .fetch_optional(db)
    .await
}

/// Keeps the sealed file of an open request, for the pod to write; none if it isn't open.
pub async fn seal(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    sealed: &str,
) -> sqlx::Result<Option<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update secret_requests set state = 'sealed', sealed = $3, closed_at = now() \
         where session_id = $1 and id = $2 and state = 'open' returning {COLUMNS}"
    )))
    .bind(session)
    .bind(id)
    .bind(sealed)
    .fetch_optional(db)
    .await
}

/// The session's sealed files its pod hasn't written yet, oldest first.
pub async fn undelivered(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from secret_requests where session_id = $1 and sealed is not null \
         order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// The pod wrote the sealed file, replacing one that was there or not: the stored copy goes. None if it was already
/// written: a write the pod was asked for twice is told once.
pub async fn written(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    replaced: bool,
) -> sqlx::Result<Option<SecretRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update secret_requests set sealed = null, delivered_at = now(), delivery_error = null, replaced = $3 \
         where session_id = $1 and id = $2 and sealed is not null returning {COLUMNS}"
    )))
    .bind(session)
    .bind(id)
    .bind(replaced)
    .fetch_optional(db)
    .await
}

/// The pod couldn't write the sealed file. The stored copy stays, for the next try (`undelivered`), and the error is
/// kept; says too whether this is its first failure, the one the agent is told of. None if it was written already.
pub async fn write_failed(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    error: &str,
) -> sqlx::Result<Option<(SecretRequestRow, bool)>> {
    let mut tx = db.begin().await?;
    let before: Option<Option<String>> = sqlx::query_scalar(
        "select delivery_error from secret_requests \
         where session_id = $1 and id = $2 and sealed is not null for update",
    )
    .bind(session)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(before) = before else {
        return Ok(None);
    };
    let row: SecretRequestRow = sqlx::query_as(AssertSqlSafe(format!(
        "update secret_requests set delivery_error = $2 where id = $1 returning {COLUMNS}"
    )))
    .bind(id)
    .bind(error)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((row, before.is_none())))
}
