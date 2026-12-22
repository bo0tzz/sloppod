//! `oauth` credentials (ADR 21, 2026-12-08): the owner's sign-in to an MCP server that only takes OAuth, with the
//! runtime as the OAuth client. Signing in (discovery, the client, the authorization request and its callback) is the
//! runtime's `oauth`; what's here is keeping the tokens, the token endpoint's requests that signing in and refreshing
//! share, and minting a fresh access token, refreshed on demand under the credential's row lock so a rotated refresh
//! token is spent once across replicas.

use chrono::{DateTime, Duration, Utc};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sloppod_base::proxy::{Reach, bounded};
use uuid::Uuid;

use super::{COLUMNS, CredentialRow, Credentials, OAUTH};

/// The most of an authorization server's answer the runtime reads.
pub const MAX_ANSWER: usize = 64 << 10;

/// A token endpoint's errors that mean the sign-in has lapsed: only the owner signing in again mends them.
const LAPSED: &[&str] = &["invalid_grant", "invalid_client", "unauthorized_client"];

/// How soon before it expires an access token is refreshed.
const MARGIN: Duration = Duration::seconds(60);

/// How the client a sign-in used came about, in the spec's order of preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Registration {
    /// Given by the owner on the sign-in form, for its issuer.
    PreRegistered,
    /// The runtime's client ID metadata document: its URL is the client ID.
    Cimd,
    /// Registered with the authorization server (RFC 7591).
    Dcr,
}

/// How the client authenticates at the token endpoint: a public client (CIMD, and DCR as the runtime registers) as
/// `none`, a confidential one with its secret as the authorization server prefers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenAuth {
    #[default]
    None,
    ClientSecretBasic,
    ClientSecretPost,
}

/// What a sign-in found and chose. It's kept on a pending sign-in and then on the credential's config, which the
/// owner sees, and every refresh uses it: a refresh never discovers again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flow {
    pub definition: Uuid,
    /// The protected resource metadata's `resource`, as it gave it: what tokens are asked for and attached to.
    pub resource: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    pub client_id: String,
    pub registration: Registration,
    #[serde(default)]
    pub token_auth: TokenAuth,
    pub scopes: Vec<String>,
}

/// An `oauth` credential's secret: never shown, never in a pod.
#[derive(Clone, Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    /// New with every sign-in and refresh: which tokens a server's answer was to, where the access token's string,
    /// which another authorization server may happen to issue too, can't say.
    #[serde(default)]
    generation: Uuid,
}

impl Tokens {
    /// Whether this access token can be attached: it isn't one from the generation a server just refused, and it
    /// hasn't expired; when no refusal asks, it doesn't expire within the margin either. One that doesn't say when it
    /// expires is used until a `401`.
    fn usable(&self, refused: Option<Uuid>, now: DateTime<Utc>) -> bool {
        match refused {
            Some(refused) => {
                self.generation != refused && self.expires_at.is_none_or(|at| at > now)
            }
            None => self.expires_at.is_none_or(|at| at - now > MARGIN),
        }
    }

    fn bearer(&self) -> Bearer {
        Bearer {
            token: self.access_token.clone(),
            generation: self.generation,
        }
    }
}

/// An access token to attach, and the generation of the sign-in's tokens it's from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bearer {
    pub token: String,
    pub generation: Uuid,
}

/// What came of a server refusing a token just refreshed (`Credentials::sign_out_refused`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The sign-in is signed out: by this refusal, or before it.
    Lapsed,
    /// Its tokens were replaced since, by a refresh or a new sign-in, so the refusal says nothing of them.
    Replaced,
}

/// A token endpoint's answer to a good request.
#[derive(Clone, Deserialize)]
pub struct Issued {
    pub access_token: String,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// When a token issued at `now` with `expires_in` expires: never said for none, at once for `0`, and an error for one
/// that's negative or past what a timestamp holds.
fn expiry(expires_in: Option<i64>, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
    let Some(seconds) = expires_in else {
        return Ok(None);
    };
    if seconds < 0 {
        return Err(format!(
            "the token endpoint gave a negative expires_in ({seconds})"
        ));
    }
    Duration::try_seconds(seconds)
        .and_then(|d| now.checked_add_signed(d))
        .map(Some)
        .ok_or_else(|| format!("the token endpoint gave an expires_in out of range ({seconds})"))
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("expires_in", &self.expires_in)
            .field("refresh_token", &self.refresh_token.is_some())
            .finish_non_exhaustive()
    }
}

/// Why a token endpoint gave no tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// It answered with an OAuth error (`invalid_grant`, …), and its description if it gave one.
    Refused {
        error: String,
        description: Option<String>,
    },
    /// It couldn't be reached, timed out, failed (`5xx`) or said to try later (`temporarily_unavailable`).
    Transient(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused {
                error,
                description: Some(description),
            } => write!(f, "{error}: {description}"),
            Self::Refused { error, .. } => f.write_str(error),
            Self::Transient(why) => f.write_str(why),
        }
    }
}

/// A request to a token endpoint, as signing in (`authorization_code`) and refreshing (`refresh_token`) both make it:
/// form-encoded `params`, with the client's ID, authenticated as `auth` says. Through `reach`, under the address
/// checks, with no redirects, 10 seconds and 64 KiB.
pub async fn token_request(
    reach: &Reach,
    endpoint: &str,
    client_id: &str,
    auth: TokenAuth,
    secret: Option<&str>,
    params: &[(&str, &str)],
) -> Result<Issued, TokenError> {
    let request = reach
        .own_request(Method::POST, endpoint)
        .map_err(|e| TokenError::Transient(format!("{e:#}")))?
        .header("accept", "application/json");
    let response = authenticated(request, params, client_id, auth, secret)
        .send()
        .await
        .map_err(|e| TokenError::Transient(format!("the token endpoint can't be reached: {e}")))?;
    let status = response.status();
    if status.is_server_error() {
        return Err(TokenError::Transient(format!(
            "the token endpoint answered {status}"
        )));
    }
    let body = bounded(response, MAX_ANSWER).await.map_err(|e| {
        TokenError::Transient(format!("reading the token endpoint's answer: {e:#}"))
    })?;
    let json: Option<Value> = serde_json::from_slice(&body).ok();
    if !status.is_success() {
        let error = json
            .as_ref()
            .and_then(|j| j["error"].as_str())
            .map(str::to_owned);
        return Err(match error {
            Some(error) if error == "temporarily_unavailable" => {
                TokenError::Transient("the authorization server is temporarily unavailable".into())
            }
            Some(error) => TokenError::Refused {
                description: json
                    .as_ref()
                    .and_then(|j| j["error_description"].as_str())
                    .map(str::to_owned),
                error,
            },
            None => TokenError::Transient(format!("the token endpoint answered {status}")),
        });
    }
    let issued: Issued = json
        .and_then(|j| serde_json::from_value(j).ok())
        .ok_or_else(|| {
            TokenError::Transient("the token endpoint's answer has no access_token".into())
        })?;
    if issued.access_token.is_empty() {
        return Err(TokenError::Transient(
            "the token endpoint gave an empty access token".into(),
        ));
    }
    if let Some(kind) = &issued.token_type
        && !kind.eq_ignore_ascii_case("bearer")
    {
        return Err(TokenError::Transient(format!(
            "the token endpoint gave a {kind} token, not a bearer one"
        )));
    }
    expiry(issued.expires_in, Utc::now()).map_err(TokenError::Transient)?;
    Ok(issued)
}

/// What a request to a signed-in server gets to attach.
#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    /// A fresh access token, and its generation.
    Token(Bearer),
    /// The sign-in has lapsed, and why: only the owner signing in again mends it.
    Lapsed(String),
    /// A refresh failed for a reason that may pass; the credential is as it was.
    Transient(String),
    /// It was deleted.
    Gone,
}

/// When and why an `oauth` credential's sign-in lapsed, if it has.
pub fn signed_out(row: &CredentialRow) -> Option<(String, String)> {
    let out = row.config.get("signed_out")?;
    Some((
        out["at"].as_str().unwrap_or_default().to_owned(),
        out["reason"].as_str().unwrap_or_default().to_owned(),
    ))
}

/// What an `oauth` credential's sign-in found and chose.
pub fn flow(row: &CredentialRow) -> Option<Flow> {
    serde_json::from_value(row.config.clone()).ok()
}

/// The scopes a server asked for with `insufficient_scope` since the last sign-in, offered at the next.
pub fn challenged(row: &CredentialRow) -> Vec<String> {
    row.config["challenged"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

impl Credentials {
    /// Keeps what a sign-in to a definition's server got, as its `oauth` credential: the one it has, replaced, so the
    /// definition and its grants don't change, or a new one named `name`. A lapse and scopes asked for since go.
    pub async fn signed_in(
        &self,
        owner: &str,
        name: &str,
        flow: &Flow,
        issued: Issued,
        client_secret: Option<&str>,
    ) -> anyhow::Result<CredentialRow> {
        let mut tx = self.db.begin().await?;
        let row = self
            .signed_in_within(&mut tx, owner, name, flow, issued, client_secret)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `signed_in`, in a transaction of the caller's, for the caller to commit.
    pub async fn signed_in_within(
        &self,
        tx: &mut sqlx::PgConnection,
        owner: &str,
        name: &str,
        flow: &Flow,
        issued: Issued,
        client_secret: Option<&str>,
    ) -> anyhow::Result<CredentialRow> {
        let tokens = Tokens {
            expires_at: expiry(issued.expires_in, Utc::now()).map_err(anyhow::Error::msg)?,
            access_token: issued.access_token,
            refresh_token: issued.refresh_token.filter(|t| !t.is_empty()),
            client_secret: client_secret.map(str::to_owned),
            generation: Uuid::now_v7(),
        };
        let sealed = self
            .vault
            .encrypt(serde_json::to_string(&tokens)?.as_bytes())?;
        let mut config = serde_json::to_value(flow)?;
        config["signed_in_at"] = json!(Utc::now());
        super::lock_kind(&mut *tx, owner, OAUTH).await?;
        let existing: Option<Uuid> = sqlx::query_scalar(
            "select id from credentials where owner = $1 and kind = $2 and config->>'definition' = $3",
        )
        .bind(owner)
        .bind(OAUTH)
        .bind(flow.definition.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let row: CredentialRow = match existing {
            Some(id) => {
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "update credentials set name = $2, config = $3, secret = $4 where id = $1 returning {COLUMNS}"
                )))
                .bind(id)
                .bind(name)
                .bind(&config)
                .bind(&sealed)
                .fetch_one(&mut *tx)
                .await?
            }
            None => {
                // One left from a definition deleted and made again under its name is taken over.
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "insert into credentials (id, owner, kind, name, config, secret, is_default) \
                     values ($1, $2, $3, $4, $5, $6, false) \
                     on conflict (owner, kind, name) do update set config = excluded.config, secret = excluded.secret \
                     returning {COLUMNS}"
                )))
                .bind(Uuid::now_v7())
                .bind(owner)
                .bind(OAUTH)
                .bind(name)
                .bind(&config)
                .bind(&sealed)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        Ok(row)
    }

    /// One of the owner's `oauth` credentials, by id, still sealed.
    pub async fn oauth(&self, owner: &str, id: Uuid) -> sqlx::Result<Option<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and owner = $2 and kind = $3"
        )))
        .bind(id)
        .bind(owner)
        .bind(OAUTH)
        .fetch_optional(&self.db)
        .await
    }

    /// The `oauth` credential of one of the owner's definitions, if it has been signed in to.
    pub async fn oauth_of(
        &self,
        owner: &str,
        definition: Uuid,
    ) -> sqlx::Result<Option<CredentialRow>> {
        self.oauth_of_in(&self.db, owner, definition).await
    }

    /// `oauth_of`, on a connection or transaction of the caller's.
    pub async fn oauth_of_in(
        &self,
        db: impl sqlx::PgExecutor<'_>,
        owner: &str,
        definition: Uuid,
    ) -> sqlx::Result<Option<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 and kind = $2 and config->>'definition' = $3"
        )))
        .bind(owner)
        .bind(OAUTH)
        .bind(definition.to_string())
        .fetch_optional(db)
        .await
    }

    /// The owner's `oauth` credentials whose sign-in has lapsed, for the dashboard's Needs you.
    pub async fn signed_out_oauth(&self, owner: &str) -> sqlx::Result<Vec<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 and kind = $2 \
             and config->'signed_out' is not null order by created_at"
        )))
        .bind(owner)
        .bind(OAUTH)
        .fetch_all(&self.db)
        .await
    }

    /// The client secret a sign-in's credential keeps, for signing in again with the same client.
    pub fn oauth_client_secret(&self, row: &CredentialRow) -> anyhow::Result<Option<String>> {
        let tokens: Tokens = serde_json::from_str(&self.reveal(row)?)?;
        Ok(tokens.client_secret)
    }

    /// An access token for a request to `resource` with an `oauth` credential: the stored one while it's good, else a
    /// refreshed one, and none if the credential was signed in to another server. `refused` is the generation of a token the server just answered `401` to, which is refreshed whatever
    /// its expiry says. Only one refresh runs per credential at a time, across replicas: it holds the credential's
    /// row while it calls the token endpoint, and one that waited for it uses what the other got.
    pub async fn access(
        &self,
        reach: &Reach,
        owner: &str,
        id: Uuid,
        resource: &str,
        refused: Option<Uuid>,
    ) -> anyhow::Result<Access> {
        let Some(row) = self.oauth(owner, id).await? else {
            return Ok(Access::Gone);
        };
        if let Some((_, why)) = signed_out(&row) {
            return Ok(Access::Lapsed(why));
        }
        if let Some(why) = elsewhere(&row, resource) {
            return Ok(Access::Lapsed(why));
        }
        let tokens: Tokens = serde_json::from_str(&self.reveal(&row)?)?;
        if tokens.usable(refused, Utc::now()) {
            return Ok(Access::Token(tokens.bearer()));
        }

        let mut tx = self.db.begin().await?;
        sqlx::query("set local lock_timeout = '15s'")
            .execute(&mut *tx)
            .await?;
        let locked: Result<Option<CredentialRow>, sqlx::Error> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select {COLUMNS} from credentials where id = $1 and owner = $2 and kind = $3 for update"
            )))
            .bind(id)
            .bind(owner)
            .bind(OAUTH)
            .fetch_optional(&mut *tx)
            .await;
        let row = match locked {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(Access::Gone),
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => {
                return Ok(Access::Transient(
                    "another request's refresh of its sign-in is taking too long".into(),
                ));
            }
            Err(e) => return Err(e.into()),
        };
        if let Some((_, why)) = signed_out(&row) {
            return Ok(Access::Lapsed(why));
        }
        if let Some(why) = elsewhere(&row, resource) {
            return Ok(Access::Lapsed(why));
        }
        let tokens: Tokens = serde_json::from_str(&self.reveal(&row)?)?;
        // Refreshed by another request while this one waited for the row.
        if tokens.usable(refused, Utc::now()) {
            return Ok(Access::Token(tokens.bearer()));
        }
        let flow = flow(&row).ok_or_else(|| anyhow::anyhow!("credential {id} has no sign-in"))?;
        let Some(refresh) = tokens.refresh_token.clone() else {
            let why = "the authorization server gave no refresh token".to_owned();
            mark_signed_out(&mut *tx, id, &why).await?;
            tx.commit().await?;
            return Ok(Access::Lapsed(why));
        };
        let issued = token_request(
            reach,
            &flow.token_endpoint,
            &flow.client_id,
            flow.token_auth,
            tokens.client_secret.as_deref(),
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("resource", &flow.resource),
            ],
        )
        .await;
        let issued = match issued {
            Ok(issued) => issued,
            Err(TokenError::Refused { error, description }) if LAPSED.contains(&error.as_str()) => {
                let why = TokenError::Refused { error, description }.to_string();
                let why = format!("the authorization server refused its refresh token: {why}");
                mark_signed_out(&mut *tx, id, &why).await?;
                tx.commit().await?;
                tracing::info!(%owner, credential = %id, reason = %why, "an OAuth sign-in lapsed");
                return Ok(Access::Lapsed(why));
            }
            Err(e) => {
                return Ok(Access::Transient(format!(
                    "refreshing its sign-in failed: {e}"
                )));
            }
        };
        let expires_at = match expiry(issued.expires_in, Utc::now()) {
            Ok(at) => at,
            Err(why) => return Ok(Access::Transient(why)),
        };
        let rotated = issued
            .refresh_token
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t != refresh);
        let refreshed = Tokens {
            expires_at,
            access_token: issued.access_token,
            // An authorization server that doesn't rotate it keeps the one it has.
            refresh_token: issued
                .refresh_token
                .filter(|t| !t.is_empty())
                .or(Some(refresh)),
            client_secret: tokens.client_secret,
            generation: Uuid::now_v7(),
        };
        let stored = async {
            let sealed = self
                .vault
                .encrypt(serde_json::to_string(&refreshed)?.as_bytes())?;
            sqlx::query("update credentials set secret = $2 where id = $1")
                .bind(id)
                .bind(&sealed)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = stored {
            // A rotated refresh token is spent already, so the sign-in is lost: better said than silently broken.
            tracing::error!(%owner, credential = %id, error = %format!("{e:#}"), "storing a refreshed OAuth sign-in; it needs signing in again");
            let why = "its refreshed tokens couldn't be stored".to_owned();
            mark_signed_out(&self.db, id, &why).await?;
            return Ok(Access::Lapsed(why));
        }
        tracing::info!(%owner, credential = %id, %rotated, expires_at = ?refreshed.expires_at, "refreshed an OAuth sign-in");
        // Kept all the same, for the refresh token it may have rotated.
        if refreshed.expires_at.is_some_and(|at| at <= Utc::now()) {
            return Ok(Access::Transient(
                "the authorization server gave an access token that has expired already".into(),
            ));
        }
        Ok(Access::Token(refreshed.bearer()))
    }

    /// Marks an `oauth` credential's sign-in as lapsed because its server refused a token of `generation`, just
    /// refreshed, if its tokens are still that generation: a refresh or a new sign-in since replaced them, and the
    /// answer to an older token says nothing of the new one.
    pub async fn sign_out_refused(
        &self,
        id: Uuid,
        generation: Uuid,
        why: &str,
    ) -> anyhow::Result<Refusal> {
        let mut tx = self.db.begin().await?;
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and kind = $2 for update"
        )))
        .bind(id)
        .bind(OAUTH)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(Refusal::Replaced);
        };
        if signed_out(&row).is_some() {
            return Ok(Refusal::Lapsed);
        }
        let tokens: Tokens = serde_json::from_str(&self.reveal(&row)?)?;
        if tokens.generation != generation {
            return Ok(Refusal::Replaced);
        }
        mark_signed_out(&mut *tx, id, why).await?;
        tx.commit().await?;
        Ok(Refusal::Lapsed)
    }

    /// Records scopes a server asked for with `insufficient_scope`, so the next sign-in offers them.
    pub async fn challenge(&self, id: Uuid, scopes: &[String]) -> sqlx::Result<()> {
        sqlx::query(
            "update credentials set config = jsonb_set(config, '{challenged}', \
             (select coalesce(jsonb_agg(distinct s), '[]') from ( \
               select jsonb_array_elements_text(coalesce(config->'challenged', '[]')) as s \
               union select unnest($2::text[])) scopes)) \
             where id = $1 and kind = $3",
        )
        .bind(id)
        .bind(scopes)
        .bind(OAUTH)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Revokes an `oauth` credential's refresh token (else its access token) at its authorization server, where it
    /// says how (RFC 7009), before it's deleted. Best effort: what goes wrong is logged, not returned.
    pub async fn revoke(&self, reach: &Reach, row: &CredentialRow) {
        let Some(flow) = flow(row) else { return };
        let Some(endpoint) = flow.revocation_endpoint.as_deref() else {
            return;
        };
        let revoked = async {
            let tokens: Tokens = serde_json::from_str(&self.reveal(row)?)?;
            let (token, hint) = match &tokens.refresh_token {
                Some(refresh) => (refresh.as_str(), "refresh_token"),
                None => (tokens.access_token.as_str(), "access_token"),
            };
            let request = authenticated(
                reach.own_request(Method::POST, endpoint)?,
                &[("token", token), ("token_type_hint", hint)],
                &flow.client_id,
                flow.token_auth,
                tokens.client_secret.as_deref(),
            );
            let status = request.send().await?.status();
            anyhow::ensure!(status.is_success(), "it answered {status}");
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = revoked {
            tracing::warn!(owner = %row.owner, credential = %row.id, error = %format!("{e:#}"), "revoking an OAuth sign-in");
        }
    }
}

/// Why an `oauth` credential's token mustn't go to `resource`, if it mustn't: it was signed in to another server.
/// Checked on the very row a token is taken from, since signing in again changes the resource in place.
fn elsewhere(row: &CredentialRow, resource: &str) -> Option<String> {
    let signed_in_to = row.config("resource").unwrap_or_default();
    (!same_resource(signed_in_to, resource)).then(|| {
        format!("it was signed in to at {signed_in_to}, and the server is at {resource} now")
    })
}

async fn mark_signed_out(db: impl sqlx::PgExecutor<'_>, id: Uuid, why: &str) -> sqlx::Result<()> {
    sqlx::query("update credentials set config = config || jsonb_build_object('signed_out', $2::jsonb) where id = $1")
        .bind(id)
        .bind(json!({"at": Utc::now(), "reason": why}))
        .execute(db)
        .await?;
    Ok(())
}

/// A request to an authorization server's endpoint with form-encoded `params`, the client authenticated as `auth`
/// says: its ID in the form for a public client, its secret in an `Authorization` header or the form for a
/// confidential one.
fn authenticated(
    mut request: reqwest::RequestBuilder,
    params: &[(&str, &str)],
    client_id: &str,
    auth: TokenAuth,
    secret: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.extend_pairs(params);
    match (auth, secret) {
        (TokenAuth::ClientSecretBasic, Some(secret)) => {
            // RFC 6749 §2.3.1: each is form-encoded before they're joined.
            let encode =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            request = request.basic_auth(encode(client_id), Some(encode(secret)));
        }
        (TokenAuth::ClientSecretPost, Some(secret)) => {
            form.append_pair("client_id", client_id);
            form.append_pair("client_secret", secret);
        }
        _ => {
            form.append_pair("client_id", client_id);
        }
    }
    request
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form.finish())
}

impl Credentials {
    /// Seals a pending sign-in's secrets (its PKCE verifier, a client secret) with the master key.
    pub fn seal(&self, secret: &str) -> anyhow::Result<Vec<u8>> {
        self.vault.encrypt(secret.as_bytes())
    }

    /// What [`Self::seal`] sealed.
    pub fn unseal(&self, sealed: &[u8]) -> anyhow::Result<String> {
        self.vault.decrypt_string(sealed)
    }
}
/// A resource's URL in the form RFC 9728 §3.3 compares: scheme and host lowercased, a default port and a fragment
/// dropped, the path kept as it is, a trailing slash included. `None` for one that isn't an http(s) URL.
pub fn canonical(url: &str) -> Option<String> {
    let mut url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    url.set_fragment(None);
    Some(url.into())
}

/// Whether a token issued for `resource` may go to a server at `url`.
pub fn same_resource(resource: &str, url: &str) -> bool {
    canonical(resource).is_some_and(|r| Some(r) == canonical(url))
}

/// The challenges of a `WWW-Authenticate` field value (RFC 9110 §11.6.1), each its scheme lowercased and its
/// parameters, names lowercased and quoted values unescaped. A `token68` is read as a parameter, which nothing asks for.
pub fn challenges(header: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut challenges: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut rest = header;
    loop {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        if rest.is_empty() {
            break;
        }
        let end = rest
            .find(|c: char| c == ',' || c == '=' || c.is_whitespace())
            .unwrap_or(rest.len());
        let token = &rest[..end];
        let after = rest[end..].trim_start();
        let Some(value) = after.strip_prefix('=') else {
            // A scheme starts the next challenge: `Bearer realm="x"`.
            challenges.push((token.to_ascii_lowercase(), Vec::new()));
            rest = &rest[end..];
            continue;
        };
        rest = value.trim_start();
        let value;
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            out.push(escaped);
                        }
                    }
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => out.push(c),
                }
            }
            value = out;
            rest = &quoted[end.min(quoted.len())..];
        } else {
            let end = rest
                .find(|c: char| c == ',' || c.is_whitespace())
                .unwrap_or(rest.len());
            value = rest[..end].to_owned();
            rest = &rest[end..];
        }
        // A parameter before any scheme belongs to no challenge.
        if let (false, Some((_, params))) = (token.is_empty(), challenges.last_mut()) {
            params.push((token.to_ascii_lowercase(), value));
        }
    }
    challenges
}

/// The parameters of the `Bearer` challenge among all of a response's `WWW-Authenticate` fields, as far as sloppod
/// needs them (`resource_metadata`, `scope`, `error`); none if it has none.
pub fn bearer_params(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .get_all(reqwest::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(challenges)
        .find(|(scheme, _)| scheme == "bearer")
        .map(|(_, params)| params)
        .unwrap_or_default()
}

pub fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

pub fn split_scopes(scope: &str) -> Vec<String> {
    scope.split_whitespace().map(str::to_owned).collect()
}

/// The `scope` a `403`'s `insufficient_scope` challenge asks for, if that's what it is.
pub fn insufficient_scope(headers: &reqwest::header::HeaderMap) -> Option<Vec<String>> {
    let params = bearer_params(headers);
    (param(&params, "error") == Some("insufficient_scope")).then(|| {
        param(&params, "scope")
            .map(split_scopes)
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_is_checked() {
        let now = Utc::now();
        assert_eq!(expiry(None, now), Ok(None));
        assert_eq!(expiry(Some(0), now), Ok(Some(now)));
        assert_eq!(expiry(Some(60), now), Ok(Some(now + Duration::seconds(60))));
        assert!(expiry(Some(-1), now).is_err());
        assert!(expiry(Some(i64::MAX), now).is_err());
        assert!(expiry(Some(i64::MAX / 1000), now).is_err());
        // One that expires at once is refreshed before it's used.
        let tokens = Tokens {
            access_token: "a".into(),
            expires_at: expiry(Some(0), now).unwrap(),
            refresh_token: None,
            client_secret: None,
            generation: Uuid::nil(),
        };
        assert!(!tokens.usable(None, now));
    }

    #[test]
    fn challenges_keep_their_schemes_apart() {
        let read = challenges(
            r#"Basic realm="a\"b", scope="basic", Bearer error=invalid_token, scope="files:read files:write", resource_metadata="https://x/.well-known/oauth-protected-resource""#,
        );
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].0, "basic");
        assert_eq!(param(&read[0].1, "realm"), Some("a\"b"));
        assert_eq!(read[1].0, "bearer");
        assert_eq!(param(&read[1].1, "scope"), Some("files:read files:write"));
        assert_eq!(param(&read[1].1, "error"), Some("invalid_token"));
        assert_eq!(challenges("Bearer"), [("bearer".to_owned(), Vec::new())]);
        assert_eq!(
            challenges("Negotiate abc==, Bearer realm = \"x\"")[1].1,
            [("realm".to_owned(), "x".to_owned())]
        );

        // Across fields, Basic first: the Bearer one is the one read.
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(
            reqwest::header::WWW_AUTHENTICATE,
            "Basic realm=\"x\", scope=\"no\"".parse().unwrap(),
        );
        headers.append(
            reqwest::header::WWW_AUTHENTICATE,
            "Bearer error=\"insufficient_scope\", scope=\"write\""
                .parse()
                .unwrap(),
        );
        assert_eq!(insufficient_scope(&headers), Some(vec!["write".to_owned()]));
        let mut basic = reqwest::header::HeaderMap::new();
        basic.append(
            reqwest::header::WWW_AUTHENTICATE,
            "Basic error=\"insufficient_scope\"".parse().unwrap(),
        );
        assert_eq!(insufficient_scope(&basic), None);
    }
}
