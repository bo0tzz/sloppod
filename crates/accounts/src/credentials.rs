//! Credentials the runtime uses on a user's behalf, stored encrypted (ADR 21).

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_base::memini::MeminiAdmin;
use sloppod_base::vault::Vault;
use sloppod_contracts::forge::{Forge, RepoName, is_hosted};
use sloppod_contracts::{Grant, SessionContext, SessionRole};
use sloppod_forgejo::Forgejo;
use sloppod_github::GitHubApp;
use sloppod_github::names::writable_repo_params;
use sloppod_protocol::api::{Credential, NewCredential, Rejected};
use sqlx::{FromRow, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

pub use sloppod_base::credential_kinds::{
    CHATGPT, CLAUDE, ENDPOINT, FORGEJO, GITHUB_APP, GITHUB_USER, MEMINI, OAUTH, TOKEN,
};

mod forgejo;
mod oauth;

pub use forgejo::bot_pushes;
pub use oauth::{
    Access, Bearer, Flow, Issued, MAX_ANSWER as OAUTH_MAX_ANSWER, Refusal, Registration, TokenAuth,
    TokenError, bearer_params, canonical as canonical_resource, challenged, challenges,
    flow as oauth_flow, insufficient_scope, param as challenge_param, same_resource, signed_out,
    split_scopes, token_request,
};

const KINDS: &[&str] = &[
    CLAUDE,
    GITHUB_APP,
    MEMINI,
    CHATGPT,
    GITHUB_USER,
    TOKEN,
    ENDPOINT,
    FORGEJO,
];

/// The kinds that are a token for repositories, which a repository grant can name (ADR 29, ADR 40).
const REPOSITORY_TOKENS: &[&str] = &[GITHUB_USER, FORGEJO];

/// Whether credentials of `kind` take a webhook secret: a GitHub App's, and a Forgejo's, whose webhooks are set up on
/// its repositories or organizations.
fn takes_webhooks(kind: &str) -> bool {
    kind == GITHUB_APP || kind == FORGEJO
}

/// Codex's OAuth client and token endpoint, which refresh a ChatGPT login.
const CHATGPT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CHATGPT_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// The accounts a model grant names, in the order they're used (ADR 29), if it names any.
pub fn accounts(grant: &Grant) -> Option<Vec<&str>> {
    let ids = grant.params.get("credentials")?.as_array()?;
    Some(ids.iter().filter_map(Value::as_str).collect())
}

/// A ChatGPT login's tokens, as stored. Refresh tokens are single-use, so the runtime is their only holder.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ChatGptTokens {
    pub access_token: String,
    refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    pub account_id: String,
}

/// Leaves the tokens out, so logging them can't leak them.
impl std::fmt::Debug for ChatGptTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatGptTokens")
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

impl ChatGptTokens {
    /// The tokens from the `auth.json` that `codex login` writes.
    fn from_auth_json(text: &str) -> Option<Self> {
        let auth: Value = serde_json::from_str(text).ok()?;
        let tokens = &auth["tokens"];
        let field = |name: &str| {
            tokens[name]
                .as_str()
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            access_token: field("access_token")?,
            refresh_token: field("refresh_token")?,
            id_token: field("id_token"),
            account_id: field("account_id")?,
        })
    }

    /// Whether the access token expires within five minutes, judging by its JWT `exp`; tokens that don't say
    /// are left alone.
    fn expires_soon(&self) -> bool {
        use base64::Engine;
        let exp = self
            .access_token
            .split('.')
            .nth(1)
            .and_then(|payload| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(payload)
                    .ok()
            })
            .and_then(|json| serde_json::from_slice::<Value>(&json).ok())
            .and_then(|claims| claims["exp"].as_i64());
        exp.is_some_and(|exp| exp - Utc::now().timestamp() < 300)
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct CredentialRow {
    pub id: Uuid,
    pub owner: String,
    pub kind: String,
    pub name: String,
    pub config: Value,
    pub secret: Vec<u8>,
    pub is_default: bool,
    pub created_at: DateTime<Utc>,
    /// A GitHub App's or a Forgejo's webhook secret (#204, ADR 40), sealed like `secret`.
    pub webhook_secret: Option<Vec<u8>>,
}

impl CredentialRow {
    pub fn to_api(&self) -> Credential {
        let mut config = self.config.clone();
        if takes_webhooks(&self.kind) {
            config["webhook"] = Value::Bool(self.webhook_secret.is_some());
        }
        if let Some(config) = config.as_object_mut() {
            config.remove(REJECTED);
        }
        Credential {
            id: self.id,
            kind: self.kind.clone(),
            name: self.name.clone(),
            config,
            default: self.is_default,
            created_at: self.created_at.to_rfc3339(),
            rejected: rejected(self),
        }
    }

    /// Whether it's a token for repositories, which a repository grant can name: a GitHub's or a Forgejo's.
    pub fn is_repository_token(&self) -> bool {
        REPOSITORY_TOKENS.contains(&self.kind.as_str())
    }

    pub fn config(&self, key: &str) -> Option<&str> {
        self.config
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    }
}

/// The account a session's model grant acts with.
pub enum Account {
    /// Still sealed.
    Found(CredentialRow),
    /// Every account the grant names was deleted since: it's refused until the owner gives it another (ADR 29).
    Gone,
    /// The owner has none of the kind.
    None,
}

/// Where a credential's config keeps that its provider refused it: `{at, reason}`.
const REJECTED: &str = "rejected";

/// When and why a credential's provider last refused it, if it has since it last worked: a ChatGPT login whose refresh
/// was refused, a token the API answers `401` for. Only the owner signing in again, or giving it a new secret, mends it.
pub fn rejected(row: &CredentialRow) -> Option<Rejected> {
    serde_json::from_value(row.config.get(REJECTED)?.clone()).ok()
}

/// Keeps that a credential's provider refused it (`refused`, why) or took it, while it still has `checked`, the sealed
/// secret the provider was sent: the row and what's kept now, if that changed. Told by [`Credentials::tell`] once it's
/// committed.
async fn set_standing(
    db: impl sqlx::PgExecutor<'_>,
    id: Uuid,
    checked: &[u8],
    refused: Option<&str>,
) -> sqlx::Result<Option<(CredentialRow, Option<Rejected>)>> {
    let Some(reason) = refused else {
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "update credentials set config = config - '{REJECTED}' \
             where id = $1 and secret = $2 and config ? '{REJECTED}' returning {COLUMNS}"
        )))
        .bind(id)
        .bind(checked)
        .fetch_optional(db)
        .await?;
        return Ok(row.map(|row| (row, None)));
    };
    let rejected = Rejected {
        at: Utc::now().to_rfc3339(),
        reason: reason.chars().take(500).collect(),
    };
    let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update credentials set config = config || jsonb_build_object('{REJECTED}', $2::jsonb) \
         where id = $1 and secret = $3 and kind <> '{OAUTH}' and config->'{REJECTED}' is null returning {COLUMNS}"
    )))
    .bind(id)
    .bind(serde_json::to_value(&rejected).expect("serializes"))
    .bind(checked)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| (row, Some(rejected))))
}

/// Where a model account's config keeps when it was last given a new secret in place.
const REPLACED_AT: &str = "replaced_at";

/// Whether a model account was given a new secret in place around `at` or since, within the time a request sent then
/// with its old secret could still be answering: what a session's agent says of its requests then can't be told apart
/// for the two secrets, so it counts for neither.
pub fn replaced_since(row: &CredentialRow, at: DateTime<Utc>) -> bool {
    row.config(REPLACED_AT)
        .and_then(|replaced| DateTime::parse_from_rfc3339(replaced).ok())
        .is_some_and(|replaced| replaced.with_timezone(&Utc) > at - chrono::TimeDelta::minutes(5))
}

/// A credential that its provider came to refuse, or that works again (`rejected: None`), as one replica saw it
/// change: the change is made once in the database, so it's told once across replicas.
#[derive(Debug, Clone)]
pub struct Standing {
    pub owner: String,
    pub id: Uuid,
    pub kind: String,
    pub name: String,
    pub rejected: Option<Rejected>,
}

/// What a failed request or turn said, when it's a model provider refusing the account it was sent with, rather than
/// something passing (an overload, a limit) or sloppod refusing it before it left (`sloppod: …`, its own words).
pub fn is_refusal(error: &str) -> bool {
    const SAID: &[&str] = &[
        "authentication_error",
        "401 unauthorized",
        "status 401",
        "api error: 401",
        "invalid api key",
        "invalid x-api-key",
        "invalid bearer token",
        "oauth token has expired",
        "oauth token has been revoked",
        "token_expired",
        "token_revoked",
        "refresh token has expired",
        "refresh token was already used",
        "refresh token was revoked",
    ];
    let error = error.to_lowercase();
    // sloppod's own words, but passing on the provider's refusal.
    if error.contains("chatgpt login was refused") {
        return true;
    }
    !error.contains("sloppod:") && SAID.iter().any(|said| error.contains(said))
}

/// A provider's refusal: its status, and what its reply's body says ([`said`]). The status alone can't tell a revoked
/// login from a reused or expired refresh token; the body can.
pub async fn refusal(mut response: reqwest::Response) -> String {
    // Enough for any error a provider means to say; a bigger body is cut, not buffered whole.
    const READ: usize = 16 * 1024;
    let status = response.status();
    let mut body = Vec::new();
    while body.len() < READ {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk[..chunk.len().min(READ - body.len())]),
            _ => break,
        }
    }
    let body = String::from_utf8_lossy(&body);
    match said(&body) {
        Some(said) => format!("{status}: {said}"),
        None => status.to_string(),
    }
}

/// What a refusal's body says, short and on one line for logs and the reason the owner is shown: the error's code and
/// message where it's JSON (OpenAI's `{"error": {"code", "message"}}`, OAuth's `error` and `error_description`,
/// `detail`), otherwise the start of the body.
fn said(body: &str) -> Option<String> {
    const MOST: usize = 300;
    let text = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let said = match serde_json::from_str::<Value>(body) {
        Ok(json) => {
            let error = &json["error"];
            let parts: Vec<String> = [
                text(&error["code"]).or_else(|| text(&error["type"])),
                text(&error["message"]),
                text(error),
                text(&json["error_description"]),
                text(&json["detail"]).or_else(|| text(&json["message"])),
            ]
            .into_iter()
            .flatten()
            .collect();
            if parts.is_empty() {
                body.to_owned()
            } else {
                parts.join(": ")
            }
        }
        Err(_) => body.to_owned(),
    };
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    if said.is_empty() {
        return None;
    }
    Some(match said.char_indices().nth(MOST) {
        Some((at, _)) => format!("{}…", &said[..at]),
        None => said,
    })
}

/// A credential request that can't be stored, with a reason for the user.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub String);

/// ChatGPT took a refresh, but its answer couldn't be read: the refresh token it was sent may be spent.
#[derive(Debug, thiserror::Error)]
#[error("ChatGPT took the refresh but its answer couldn't be read: {0}")]
struct UnreadRefresh(String);

/// Why a credential isn't given a new secret in place ([`Credentials::replace_secret`]).
#[derive(Debug)]
pub enum NotReplaced {
    Invalid(Invalid),
    /// A ChatGPT login for another account than the credential's, which the owner has to confirm.
    OtherAccount(String),
}

impl From<Invalid> for NotReplaced {
    fn from(invalid: Invalid) -> Self {
        Self::Invalid(invalid)
    }
}

const COLUMNS: &str =
    "id, owner, kind, name, config, secret, is_default, created_at, webhook_secret";

/// A client, with the sealed secret it was built from.
type Built<Client> = (Vec<u8>, Arc<Client>);

pub struct Credentials {
    db: PgPool,
    vault: Vault,
    /// Clients built from GitHub Apps' keys and GitHub tokens, each with the sealed secret it was built from: a secret
    /// given in place on another replica (`replace_secret`) makes this one build it again.
    github: Mutex<HashMap<Uuid, Built<GitHubApp>>>,
    /// The Forgejo clients, by credential, as [`Built`] is.
    forgejo: Mutex<HashMap<Uuid, Built<Forgejo>>>,
    /// When this replica last started reading each repository token's reach again for a miss, whether or not it
    /// succeeded: a refused token or its forge being down records no `checked_at`, and concurrent misses would each
    /// read it.
    reach_tries: std::sync::Mutex<HashMap<Uuid, DateTime<Utc>>>,
    http: reqwest::Client,
    /// GitHub's REST API, as the GitHub Apps and tokens call it: a fake one for end-to-end tests (`SLOPPOD_GITHUB_API`).
    github_api: String,
    /// Where every Forgejo's requests go instead of its own host: a fake one in tests.
    forgejo_base: Option<String>,
    /// Where ChatGPT logins are refreshed: a fake endpoint in tests.
    chatgpt_token_url: String,
    /// Each credential that its provider came to refuse, or that works again ([`Standing`]).
    standing: tokio::sync::broadcast::Sender<Standing>,
}

fn has_userinfo(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| !u.username().is_empty() || u.password().is_some())
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// The names a credential is given under `key`, such as an endpoint's models: a list, or one string of them separated
/// by commas or whitespace, as a form sends them. Each once, in order.
fn listed_names(config: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    let names: Vec<String> = match config.get(key) {
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(names)) => names
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let mut listed: Vec<String> = Vec::new();
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        if !listed.iter().any(|m| m == name) {
            listed.push(name.to_owned());
        }
    }
    listed
}

/// The context windows an endpoint credential is given for its models, in tokens (#461): an object, or one string of
/// `model=tokens` pairs separated by commas or whitespace, as a form sends them. Each names one of `models`.
fn endpoint_context_windows(
    config: &serde_json::Map<String, Value>,
    models: &[String],
) -> Result<serde_json::Map<String, Value>, String> {
    let pairs: Vec<(String, Option<u64>)> = match config.get("context_windows") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(windows)) => windows
            .iter()
            .map(|(model, tokens)| (model.clone(), tokens.as_u64()))
            .collect(),
        Some(Value::String(windows)) => windows
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|pair| !pair.is_empty())
            .map(|pair| match pair.rsplit_once('=') {
                Some((model, tokens)) => (model.trim().to_owned(), tokens.trim().parse().ok()),
                None => (pair.to_owned(), None),
            })
            .collect(),
        Some(_) => {
            return Err("context windows are model=tokens pairs, e.g. qwen3-coder=262144".into());
        }
    };
    let mut windows = serde_json::Map::new();
    for (model, tokens) in pairs {
        if !models.contains(&model) {
            return Err(format!(
                "{model} has a context window but isn't one of the endpoint's models"
            ));
        }
        match tokens {
            Some(tokens) if tokens >= 1000 => {
                windows.insert(model, tokens.into());
            }
            _ => {
                return Err(format!(
                    "{model}'s context window is a number of tokens (at least 1000), e.g. {model}=262144"
                ));
            }
        }
    }
    Ok(windows)
}

/// The repository a token (`github-user` or `forgejo`) reaches that's `wanted`, as its forge names it: one it listed when
/// it was added, or, when it listed more than were read, any well-formed name on that forge, which then decides on it
/// when it's used. A token reaches nothing on another forge than its own (ADR 40).
pub fn token_reaches(row: &CredentialRow, wanted: &str) -> Option<String> {
    if row.kind == FORGEJO {
        return forgejo::reaches(row, wanted);
    }
    let listed: Vec<&str> = row.config["repositories"]
        .as_array()
        .map(|repos| repos.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    match sloppod_contracts::find_repo(listed, wanted) {
        Some(repo) => Some(repo.to_owned()),
        None if row.config["more_repositories"].as_bool() == Some(true)
            && sloppod_contracts::is_repo_name(wanted) =>
        {
            Some(wanted.to_owned())
        }
        None => None,
    }
}

/// A credential's config with the `repositories` the user names now, if they do, which only a Forgejo's token takes;
/// none named has them read from the Forgejo.
fn with_repositories(
    row: &CredentialRow,
    repositories: Option<Value>,
) -> Result<serde_json::Map<String, Value>, Invalid> {
    let mut config = row.config.as_object().cloned().unwrap_or_default();
    if let Some(repositories) = repositories {
        if row.kind != FORGEJO {
            return Err(Invalid(
                "only a Forgejo token comes with the `repositories` it's for".into(),
            ));
        }
        config.insert("repositories".into(), repositories);
        let named = !listed_names(&config, "repositories").is_empty();
        config.insert("listed".into(), named.into());
    }
    Ok(config)
}

/// The params of a writable grant of `repo` to `session` ([`writable_repo_params`]) that it acts on with `token`, or
/// with the GitHub App.
pub fn acting_repo_params(
    repo: &str,
    session: Uuid,
    branches: Option<&str>,
    token: Option<&CredentialRow>,
) -> Result<Value, String> {
    let mut params = writable_repo_params(repo, session, branches)?;
    if let (Some(params), Some(Value::Object(acting))) = (
        params.as_object_mut(),
        token.map(CredentialRow::acting_params),
    ) {
        params.extend(acting);
    }
    Ok(params)
}

/// Whether reading a token's reach again could find it reaching `wanted`: not one on another forge.
fn could_reach(token: &CredentialRow, wanted: &str) -> bool {
    if token.kind == FORGEJO {
        return forgejo::could_reach(token, wanted);
    }
    sloppod_contracts::is_repo_name(wanted)
}

/// How long after a repository token's reach was read [`Credentials::reaching`] trusts it on a miss.
pub const REACH_FRESH_FOR: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

/// How often every repository token's reach is read again ([`Credentials::refresh_repository_tokens`]).
pub const REACH_READ_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// How long after a `github-user` token's reach was read GraphQL's narrow-token rule (ADR 29) trusts it: one
/// scheduled read's interval, with room for a run that comes late, so a token whose reads keep failing stops counting
/// as narrow.
pub const REACH_TRUSTED_FOR: chrono::TimeDelta = chrono::TimeDelta::minutes(90);

/// When a repository token's reach was last read from its forge: when it was refreshed, or else added.
pub fn reach_read_at(token: &CredentialRow) -> DateTime<Utc> {
    token
        .config("checked_at")
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or(token.created_at, |at| at.with_timezone(&Utc))
}

/// Whether a token is one a `github-user` credential can hold: a fine-grained one, which can be narrowed to
/// repositories, and not a classic one, which reaches everything its user can.
fn user_token_shape(token: &str) -> Result<(), &'static str> {
    if token.starts_with("ghp_") {
        Err(
            "that's a classic token, which can't be narrowed to repositories; make a fine-grained one instead",
        )
    } else if !token.starts_with("github_pat_") {
        Err("expected a fine-grained personal access token, which starts with github_pat_")
    } else {
        Ok(())
    }
}

/// Serialises changes to which of an owner's credentials of a kind is the default, until the transaction ends.
async fn lock_kind(tx: &mut sqlx::PgConnection, owner: &str, kind: &str) -> sqlx::Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext($1 || '/' || $2))")
        .bind(owner)
        .bind(kind)
        .execute(tx)
        .await
        .map(|_| ())
}

impl Credentials {
    /// The master key, for the runtime's other secrets kept sealed, like published files' links.
    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    pub async fn new(db: PgPool, vault: Vault) -> anyhow::Result<Self> {
        Ok(Self {
            db,
            vault,
            github: Mutex::default(),
            forgejo: Mutex::default(),
            reach_tries: Default::default(),
            github_api: sloppod_github::API.to_owned(),
            forgejo_base: None,
            chatgpt_token_url: CHATGPT_TOKEN_URL.to_owned(),
            standing: tokio::sync::broadcast::channel(64).0,
            // The refresh runs while a session's request waits on the authorizer, which Envoy gives 10 s.
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()?,
        })
    }

    /// Each credential that its provider comes to refuse, or that works again, as this replica sees it change.
    pub fn standing(&self) -> tokio::sync::broadcast::Receiver<Standing> {
        self.standing.subscribe()
    }

    fn announce(&self, row: &CredentialRow, rejected: Option<Rejected>) {
        let _ = self.standing.send(Standing {
            owner: row.owner.clone(),
            id: row.id,
            kind: row.kind.clone(),
            name: row.name.clone(),
            rejected,
        });
    }

    /// Keeps that a credential's provider refused it, and why, unless it's kept already: the first refusal since it
    /// last worked is the one told ([`Self::standing`]). Only while it still has `checked`, the (sealed) secret the
    /// provider refused: one replaced or refreshed since isn't the one refused. Says whether it was news.
    pub async fn reject(&self, id: Uuid, checked: &[u8], reason: &str) -> sqlx::Result<bool> {
        let changed = set_standing(&self.db, id, checked, Some(reason)).await?;
        Ok(self.tell(changed))
    }

    /// Tells of a change [`set_standing`] made, once it's committed. Says whether there was one.
    fn tell(&self, changed: Option<(CredentialRow, Option<Rejected>)>) -> bool {
        let Some((row, rejected)) = changed else {
            return false;
        };
        match &rejected {
            Some(rejected) => {
                tracing::warn!(owner = %row.owner, credential = %row.id, kind = %row.kind, reason = %rejected.reason, "a credential's provider refused it; it needs signing in again")
            }
            None => {
                tracing::info!(owner = %row.owner, credential = %row.id, kind = %row.kind, "a credential its provider refused works again")
            }
        }
        self.announce(&row, rejected);
        true
    }

    /// Keeps that a credential worked with `checked`, the (sealed) secret the provider took, clearing a refusal kept
    /// of it. Says whether there was one.
    pub async fn accept(&self, id: Uuid, checked: &[u8]) -> sqlx::Result<bool> {
        let changed = set_standing(&self.db, id, checked, None).await?;
        Ok(self.tell(changed))
    }

    /// [`Self::reject`] or [`Self::accept`], by whether the provider refused it, logging a failure to keep it.
    pub async fn keep_standing(&self, id: Uuid, checked: &[u8], refused: Option<&str>) {
        let kept = match refused {
            Some(reason) => self.reject(id, checked, reason).await,
            None => self.accept(id, checked).await,
        };
        if let Err(e) = kept {
            tracing::warn!(credential = %id, error = %e, "keeping whether a credential's provider refuses it");
        }
    }

    /// The owner's credentials whose provider refuses them, for the dashboard.
    pub async fn rejected(&self, owner: &str) -> sqlx::Result<Vec<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 and config ? '{REJECTED}' order by created_at"
        )))
        .bind(owner)
        .fetch_all(&self.db)
        .await
    }

    /// Calls GitHub's REST API at `api` rather than GitHub's own, e.g. a fake one in end-to-end tests.
    pub fn with_github_api(mut self, api: Option<String>) -> Self {
        if let Some(api) = api {
            self.github_api = api;
        }
        self
    }

    #[cfg(test)]
    fn with_chatgpt_token_url(mut self, url: String) -> Self {
        self.chatgpt_token_url = url;
        self
    }

    pub async fn list(&self, owner: &str) -> sqlx::Result<Vec<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 order by kind, created_at"
        )))
        .bind(owner)
        .fetch_all(&self.db)
        .await
    }

    pub async fn create(
        &self,
        owner: &str,
        new: NewCredential,
    ) -> anyhow::Result<Result<CredentialRow, Invalid>> {
        let name = new.name.trim().to_owned();
        if new.kind == OAUTH {
            return Ok(Err(Invalid(
                "an oauth credential is made by signing in to its server, from its capability in Settings".into(),
            )));
        }
        if !KINDS.contains(&new.kind.as_str()) {
            return Ok(Err(Invalid(format!(
                "unknown kind {}; expected one of {}",
                new.kind,
                KINDS.join(", ")
            ))));
        }
        if name.is_empty() || new.secret.trim().is_empty() {
            return Ok(Err(Invalid("a name and a secret are required".into())));
        }
        let (stored_config, secret) = match self.checked(&new).await? {
            Ok(checked) => checked,
            Err(why) => return Ok(Err(why)),
        };
        let sealed = self.vault.encrypt(secret.as_bytes())?;
        let mut tx = self.db.begin().await?;
        lock_kind(&mut tx, owner, &new.kind).await?;
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "insert into credentials (id, owner, kind, name, config, secret, is_default) \
             values ($1, $2, $3, $4, $5, $6, not exists (select 1 from credentials where owner = $2 and kind = $3 and is_default)) \
             on conflict (owner, kind, name) do nothing returning {COLUMNS}"
        )))
        .bind(Uuid::now_v7())
        .bind(owner)
        .bind(&new.kind)
        .bind(&name)
        .bind(&stored_config)
        .bind(&sealed)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(Err(Invalid(format!(
                "there's already a {} credential named {name}",
                new.kind
            ))));
        };
        tracing::info!(%owner, credential = %row.id, kind = %row.kind, name = %row.name, "a credential was added");
        Ok(Ok(row))
    }

    /// Gives one of the owner's credentials a new secret in place, e.g. a ChatGPT login signed in to again or a token
    /// made anew, so the grants naming it, its default and what's known of its limits stay with it: checked as one
    /// added would be, with the config it has (what's derived from the secret read again, like a GitHub token's
    /// reach), and no longer refused. A GitHub or Forgejo token must be the same user's there, since its grants chose
    /// that identity (ADR 29); a Forgejo's, whose specific repositories are named when it's made, can come with other
    /// `repositories` than the user named before. A ChatGPT login is refreshed first, so one that's dead already isn't kept, and must be the
    /// same account unless `other_account`. `None` if it isn't one of theirs; an `oauth` sign-in is renewed by
    /// signing in again instead.
    pub async fn replace_secret(
        &self,
        owner: &str,
        id: Uuid,
        secret: &str,
        other_account: bool,
        repositories: Option<Value>,
    ) -> anyhow::Result<Option<Result<CredentialRow, NotReplaced>>> {
        let Some(row) = self.get(owner, id).await? else {
            return Ok(None);
        };
        if row.kind == OAUTH {
            return Ok(Some(Err(Invalid(
                "an oauth sign-in is renewed by signing in to its server again, from its capability in Settings"
                    .into(),
            )
            .into())));
        }
        if secret.trim().is_empty() {
            return Ok(Some(Err(Invalid("a secret is required".into()).into())));
        }
        let mut config = match with_repositories(&row, repositories) {
            Ok(config) => config,
            Err(why) => return Ok(Some(Err(why.into()))),
        };
        config.remove(REJECTED);
        let new = NewCredential {
            kind: row.kind.clone(),
            name: row.name.clone(),
            config,
            secret: secret.to_owned(),
        };
        let (mut stored_config, mut secret) = match self.checked(&new).await? {
            Ok(checked) => checked,
            Err(why) => return Ok(Some(Err(why.into()))),
        };
        let was = |key: &str| row.config(key).unwrap_or_default().to_owned();
        let is = |key: &str| stored_config[key].as_str().unwrap_or_default().to_owned();
        // By the forge's number for the user, which a rename keeps and nobody else is given; a token added before it was
        // kept is known only by its login, as is a Forgejo's that doesn't say it.
        let same_user = match (
            row.config["user_id"].as_u64(),
            stored_config["user_id"].as_u64(),
        ) {
            (Some(before), Some(after)) => after == before,
            (Some(_), None) if row.kind == GITHUB_USER => false,
            _ if row.kind == GITHUB_USER => is("login") == was("login"),
            _ => is("login").eq_ignore_ascii_case(&was("login")),
        };
        if row.is_repository_token() && !same_user {
            let forge = if row.kind == FORGEJO {
                "Forgejo"
            } else {
                "GitHub"
            };
            return Ok(Some(Err(Invalid(format!(
                "this token is another {forge} user's ({}) than {}'s ({}); add it as another token instead",
                is("login"),
                row.name,
                was("login")
            ))
            .into())));
        }
        if row.kind == CHATGPT {
            if !other_account
                && !was("account_id").is_empty()
                && is("account_id") != was("account_id")
            {
                return Ok(Some(Err(NotReplaced::OtherAccount(format!(
                    "this login is for another ChatGPT account ({}) than {}'s ({}), so what's known of its limits would be the old account's",
                    is("account_id"),
                    row.name,
                    was("account_id")
                )))));
            }
            let mut tokens: ChatGptTokens = serde_json::from_str(&secret)?;
            match self.refresh_chatgpt_tokens(&mut tokens).await {
                Ok(()) => secret = serde_json::to_string(&tokens)?,
                Err(e) if is_refusal(&e.to_string()) => {
                    return Ok(Some(Err(Invalid(format!(
                        "ChatGPT refused this login: {e:#}. Sign in with `codex login` again and paste the new auth.json without using that login elsewhere"
                    ))
                    .into())));
                }
                Err(e) if e.downcast_ref::<UnreadRefresh>().is_some() => {
                    return Ok(Some(Err(Invalid(format!(
                        "{e:#}, so this login may be spent already; the credential is left as it was. Sign in with `codex login` again and paste the new auth.json"
                    ))
                    .into())));
                }
                // ChatGPT couldn't be asked: kept as given, for the next refresh to check.
                Err(e) => {
                    tracing::warn!(owner, credential = %id, error = %e, "checking a new ChatGPT login; kept unchecked");
                }
            }
        }
        stored_config[REPLACED_AT] = Value::from(Utc::now().to_rfc3339());
        let sealed = self.vault.encrypt(secret.as_bytes())?;
        // Not while a refresh is out with the old login, whose answer it would store over this one.
        let _refreshing = sloppod_base::locks::LOCKS
            .lock(&self.db, &format!("sloppod.chatgpt_refresh:{id}"))
            .await?;
        let replaced: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "update credentials set secret = $3, config = $4 where id = $1 and owner = $2 returning {COLUMNS}"
        )))
        .bind(id)
        .bind(owner)
        .bind(&sealed)
        .bind(&stored_config)
        .fetch_optional(&self.db)
        .await?;
        let Some(replaced) = replaced else {
            return Ok(None);
        };
        if rejected(&row).is_some() {
            self.announce(&replaced, None);
        }
        tracing::info!(%owner, credential = %id, kind = %replaced.kind, was_refused = rejected(&row).is_some(), "a credential was given a new secret");
        Ok(Some(Ok(replaced)))
    }

    /// What a new credential keeps, checked: its config as stored and its secret, or why it can't be kept.
    async fn checked(
        &self,
        new: &NewCredential,
    ) -> anyhow::Result<Result<(Value, String), Invalid>> {
        let mut secret = new.secret.trim().to_owned();
        let config = |key: &str| {
            new.config
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        };
        let stored_config = match new.kind.as_str() {
            GITHUB_APP => {
                let app_id = config("app_id");
                if app_id.is_empty() || !app_id.chars().all(|c| c.is_ascii_digit()) {
                    return Ok(Err(Invalid("a GitHub App needs its numeric app_id".into())));
                }
                if let Err(e) = GitHubApp::new(app_id.to_owned(), secret.as_bytes()) {
                    return Ok(Err(Invalid(format!(
                        "the private key doesn't parse: {e:#}"
                    ))));
                }
                serde_json::json!({"app_id": app_id})
            }
            MEMINI => {
                let url = config("url").trim_end_matches('/');
                if host_of(url).is_none() {
                    return Ok(Err(Invalid(
                        "memini needs its base URL, e.g. https://memini.example".into(),
                    )));
                }
                // The config is shown back by the API, unlike the secret.
                if has_userinfo(url) {
                    return Ok(Err(Invalid(
                        "memini's URL can't hold a username or password; the admin key goes in the secret".into(),
                    )));
                }
                let mut stored = serde_json::json!({"url": url});
                if !config("home").is_empty() {
                    stored["home"] = Value::from(config("home"));
                }
                stored
            }
            CHATGPT => {
                let Some(tokens) = ChatGptTokens::from_auth_json(&secret) else {
                    return Ok(Err(Invalid(
                        "paste the whole ~/.codex/auth.json from a `codex login` made just for sloppod".into(),
                    )));
                };
                secret = serde_json::to_string(&tokens)?;
                serde_json::json!({"account_id": tokens.account_id})
            }
            GITHUB_USER => {
                if let Err(why) = user_token_shape(&secret) {
                    return Ok(Err(Invalid(why.into())));
                }
                match self.inspect_user_token(&secret).await? {
                    Ok(config) => config,
                    Err(why) => return Ok(Err(why)),
                }
            }
            FORGEJO => match self.inspect_forgejo(&new.config, &secret).await {
                Ok(Ok(config)) => config,
                Ok(Err(why)) => return Ok(Err(why)),
                // Most likely an address mistyped, or one that the runtime can't reach.
                Err(e) => return Ok(Err(Invalid(format!("{e:#}")))),
            },
            ENDPOINT => {
                let url = config("url").trim_end_matches('/');
                let scheme_ok =
                    reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
                if !scheme_ok || host_of(url).is_none() {
                    return Ok(Err(Invalid(
                        "an endpoint needs its base URL, e.g. http://litellm.ai.svc.cluster.local:4000".into(),
                    )));
                }
                if has_userinfo(url) {
                    return Ok(Err(Invalid(
                        "the endpoint's URL can't hold a username or password; its key goes in the secret".into(),
                    )));
                }
                let models = listed_names(&new.config, "models");
                if models.is_empty() {
                    return Ok(Err(Invalid(
                        "name at least one model the endpoint serves, e.g. qwen3-coder".into(),
                    )));
                }
                match endpoint_context_windows(&new.config, &models) {
                    Ok(windows) if windows.is_empty() => {
                        serde_json::json!({"url": url, "models": models})
                    }
                    Ok(windows) => {
                        serde_json::json!({"url": url, "models": models, "context_windows": windows})
                    }
                    Err(why) => return Ok(Err(Invalid(why))),
                }
            }
            TOKEN => match config("header") {
                "" => serde_json::json!({}),
                header
                    if header
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-') =>
                {
                    serde_json::json!({"header": header.to_ascii_lowercase()})
                }
                _ => {
                    return Ok(Err(Invalid(
                        "a header name is letters, digits and dashes".into(),
                    )));
                }
            },
            _ => serde_json::json!({}),
        };
        Ok(Ok((stored_config, secret)))
    }

    pub async fn set_default(&self, owner: &str, id: Uuid) -> sqlx::Result<Option<CredentialRow>> {
        let mut tx = self.db.begin().await?;
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and owner = $2"
        )))
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(None) };
        lock_kind(&mut tx, owner, &row.kind).await?;
        // Two steps: the index allowing one default per kind is checked row by row, so one statement swapping it
        // could briefly have two.
        sqlx::query(
            "update credentials set is_default = false where owner = $1 and kind = $2 and is_default and id <> $3",
        )
        .bind(owner)
        .bind(&row.kind)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update credentials set is_default = true where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(CredentialRow {
            is_default: true,
            ..row
        }))
    }

    /// Deletes a credential; another of its kind becomes the default if it was.
    pub async fn delete(&self, owner: &str, id: Uuid) -> anyhow::Result<bool> {
        let mut tx = self.db.begin().await?;
        let kind: Option<(String,)> =
            sqlx::query_as("select kind from credentials where id = $1 and owner = $2")
                .bind(id)
                .bind(owner)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((kind,)) = kind else {
            return Ok(false);
        };
        lock_kind(&mut tx, owner, &kind).await?;
        let deleted = sqlx::query("delete from credentials where id = $1 and owner = $2")
            .bind(id)
            .bind(owner)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        // The oldest left becomes the default, unless one already is (made so while this waited for the lock).
        sqlx::query(
            "update credentials set is_default = true where id = \
             (select id from credentials where owner = $1 and kind = $2 order by created_at limit 1) \
             and not exists (select 1 from credentials where owner = $1 and kind = $2 and is_default)",
        )
        .bind(owner)
        .bind(&kind)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if !deleted {
            return Ok(false);
        }
        self.github.lock().await.remove(&id);
        self.forgejo.lock().await.remove(&id);
        tracing::info!(%owner, credential = %id, %kind, "a credential was deleted");
        Ok(true)
    }

    /// Sets or, with `None`, clears the webhook secret of one of the owner's GitHub Apps (#204) or Forgejos (ADR 40).
    /// `None` for a credential that isn't one of theirs of those kinds.
    pub async fn set_webhook_secret(
        &self,
        owner: &str,
        id: Uuid,
        secret: Option<&str>,
    ) -> anyhow::Result<Result<Option<CredentialRow>, Invalid>> {
        let sealed = match secret.map(str::trim) {
            Some("") => {
                return Ok(Err(Invalid(
                    "a webhook secret can't be empty; send null to clear it".into(),
                )));
            }
            Some(secret) => Some(self.vault.encrypt(secret.as_bytes())?),
            None => None,
        };
        let Some(row) = self
            .get(owner, id)
            .await?
            .filter(|row| takes_webhooks(&row.kind))
        else {
            return Ok(Ok(None));
        };
        sqlx::query("update credentials set webhook_secret = $1 where id = $2 and owner = $3")
            .bind(&sealed)
            .bind(id)
            .bind(owner)
            .execute(&self.db)
            .await?;
        Ok(Ok(Some(CredentialRow {
            webhook_secret: sealed,
            ..row
        })))
    }

    /// Every GitHub App's webhook secret, of every owner, unsealed, with the owner: those of the App `app_id` names,
    /// or all of them when it isn't known. Several owners can add the same App.
    pub async fn webhook_secrets(
        &self,
        app_id: Option<&str>,
    ) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let sealed: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "select owner, webhook_secret from credentials where kind = $1 and webhook_secret is not null \
             and ($2::text is null or config->>'app_id' = $2)",
        )
        .bind(GITHUB_APP)
        .bind(app_id)
        .fetch_all(&self.db)
        .await?;
        sealed
            .iter()
            .map(|(owner, sealed)| Ok((owner.clone(), self.vault.decrypt(sealed)?)))
            .collect()
    }

    /// Every Forgejo credential with its webhook secret set, of every owner, with the secret unsealed. Each user sets
    /// their own, so a delivery signed with one speaks only for its owner, and only of what its token reaches
    /// ([`token_reaches`]).
    pub async fn forgejo_webhook_secrets(&self) -> anyhow::Result<Vec<(CredentialRow, Vec<u8>)>> {
        let rows: Vec<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where kind = $1 and webhook_secret is not null"
        )))
        .bind(FORGEJO)
        .fetch_all(&self.db)
        .await?;
        rows.into_iter()
            .filter_map(|row| {
                let sealed = row.webhook_secret.clone()?;
                Some(self.vault.decrypt(&sealed).map(|secret| (row, secret)))
            })
            .collect()
    }

    /// Whether one of the owner's Forgejos on `host` has its webhook secret set, so deliveries from there are taken.
    pub async fn has_forgejo_webhook(&self, owner: &str, host: &str) -> sqlx::Result<bool> {
        sqlx::query_scalar(
            "select exists (select 1 from credentials where owner = $1 and kind = $2 \
             and lower(config->>'host') = lower($3) and webhook_secret is not null)",
        )
        .bind(owner)
        .bind(FORGEJO)
        .bind(host)
        .fetch_one(&self.db)
        .await
    }

    /// Whether the owner's GitHub App has its webhook secret set, so its deliveries are taken (#204).
    pub async fn has_webhook(&self, owner: &str) -> sqlx::Result<bool> {
        Ok(self
            .default_row(owner, GITHUB_APP)
            .await?
            .is_some_and(|row| row.webhook_secret.is_some()))
    }

    /// Whether the owner has a credential of a kind, without decrypting it.
    pub async fn has_default(&self, owner: &str, kind: &str) -> sqlx::Result<bool> {
        Ok(self.default_row(owner, kind).await?.is_some())
    }

    /// Every owner's credentials of a kind, still sealed.
    pub async fn of_kind(&self, kind: &str) -> sqlx::Result<Vec<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where kind = $1 order by owner, created_at"
        )))
        .bind(kind)
        .fetch_all(&self.db)
        .await
    }

    /// The owner's default credential of a kind, still sealed.
    pub async fn default_row(
        &self,
        owner: &str,
        kind: &str,
    ) -> sqlx::Result<Option<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 and kind = $2 and is_default"
        )))
        .bind(owner)
        .bind(kind)
        .fetch_optional(&self.db)
        .await
    }

    /// The owner's default credential of a kind, with its decrypted secret.
    pub async fn secret(
        &self,
        owner: &str,
        kind: &str,
    ) -> anyhow::Result<Option<(CredentialRow, String)>> {
        let Some(row) = self.default_row(owner, kind).await? else {
            return Ok(None);
        };
        let secret = self.vault.decrypt_string(&row.secret)?;
        Ok(Some((row, secret)))
    }

    /// [`Self::account`], for a request it's attached to: kept as the account the session last used, where every
    /// replica reads it, since the authorizer that attaches it runs on whichever replica Envoy picked, not
    /// necessarily the session's owner (ADR 38). The row is only written when the account changes.
    pub async fn attach(&self, session: &SessionContext, kind: &str) -> sqlx::Result<Account> {
        let account = self.account(session, kind).await?;
        if let Account::Found(row) = &account {
            sqlx::query(
                // Checked before the insert, so attaching the same account again neither writes nor locks the row;
                // checked again on conflict, so a concurrent request making the same switch keeps the previous account.
                "insert into session_attached_accounts (session_id, kind, credential_id)
                 select $1, $2, $3 where not exists (
                     select 1 from session_attached_accounts
                     where session_id = $1 and kind = $2 and credential_id = $3
                 )
                 on conflict (session_id, kind) do update
                 set previous_credential_id = session_attached_accounts.credential_id,
                     credential_id = excluded.credential_id, attached_at = now()
                 where session_attached_accounts.credential_id <> excluded.credential_id",
            )
            .bind(&session.session_id)
            .bind(kind)
            .bind(row.id)
            .execute(&self.db)
            .await?;
        }
        Ok(account)
    }

    /// The model a session runs on, `None` for its agent's default or a caller that isn't a session.
    pub async fn session_model(&self, session_id: &str) -> sqlx::Result<Option<String>> {
        let Ok(id) = session_id.parse::<Uuid>() else {
            return Ok(None);
        };
        Ok(
            sqlx::query_scalar("select model from sessions where id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?
                .flatten(),
        )
    }

    /// The id of the account last attached to a session's requests for a kind, on any replica.
    pub async fn attached(&self, session_id: &str, kind: &str) -> sqlx::Result<Option<Uuid>> {
        sqlx::query_scalar(
            "select credential_id from session_attached_accounts where session_id = $1 and kind = $2",
        )
        .bind(session_id)
        .bind(kind)
        .fetch_optional(&self.db)
        .await
    }

    /// The id of the account attached to a session's requests for a kind as of a moment, for a quota report that
    /// arrived then: one attached since, on any replica, isn't the one the report is about (#252). The moment is the
    /// runtime's clock and the change the database's, so this relies on their clocks agreeing.
    pub async fn attached_as_of(
        &self,
        session_id: &str,
        kind: &str,
        at: DateTime<Utc>,
    ) -> sqlx::Result<Option<Uuid>> {
        let id: Option<Option<Uuid>> = sqlx::query_scalar(
            "select case when attached_at > $3 then previous_credential_id else credential_id end
             from session_attached_accounts where session_id = $1 and kind = $2",
        )
        .bind(session_id)
        .bind(kind)
        .bind(at)
        .fetch_optional(&self.db)
        .await?;
        Ok(id.flatten())
    }

    /// The account a session last used for a kind: the one last attached to its requests, if it's still there,
    /// otherwise the one it would use now.
    pub async fn used(
        &self,
        session: &SessionContext,
        kind: &str,
    ) -> sqlx::Result<Option<CredentialRow>> {
        let attached = self.attached(&session.session_id, kind).await?;
        self.used_as_of(session, kind, attached).await
    }

    /// [`Self::used`], with the account that was attached when it was read.
    pub async fn used_as_of(
        &self,
        session: &SessionContext,
        kind: &str,
        attached: Option<Uuid>,
    ) -> sqlx::Result<Option<CredentialRow>> {
        if let Some(id) = attached
            && let Some(row) = self.owned(&session.owner, kind, &id.to_string()).await?
        {
            return Ok(Some(row));
        }
        Ok(match self.account(session, kind).await? {
            Account::Found(row) => Some(row),
            _ => None,
        })
    }

    /// The account a session's model grant acts with (ADR 29), for a kind of account (`claude`, `chatgpt`): the first
    /// of [`Self::accounts`] that can serve the session's model (#252, [`crate::quota::limit_for`]), or the first if
    /// none can.
    pub async fn account(&self, session: &SessionContext, kind: &str) -> sqlx::Result<Account> {
        let accounts = self.accounts(session, kind).await?;
        let now = Utc::now();
        let mut model = None;
        for account in &accounts {
            let Some(quota) = crate::quota::for_credential(&self.db, account.id, now).await? else {
                return Ok(Account::Found(account.clone()));
            };
            if crate::quota::limit_for(&quota, None).is_none() {
                return Ok(Account::Found(account.clone()));
            }
            if quota.limited {
                continue;
            }
            if model.is_none() {
                model = Some(self.session_model(&session.session_id).await?);
            }
            if crate::quota::limit_for(&quota, model.as_ref().and_then(Option::as_deref)).is_none()
            {
                return Ok(Account::Found(account.clone()));
            }
        }
        Ok(match accounts.into_iter().next() {
            Some(first) => Account::Found(first),
            None if self.named_accounts(session, kind).await?.is_some() => Account::Gone,
            None => Account::None,
        })
    }

    /// The accounts of a kind a session can use, in order: those its model grant names that are still there. A grant
    /// that names none, made before the owner had an account of the kind, uses the owner's default, and so do the
    /// runtime's judgements (ADR 26), whatever their session's grant says.
    pub async fn accounts(
        &self,
        session: &SessionContext,
        kind: &str,
    ) -> sqlx::Result<Vec<CredentialRow>> {
        let named = match session.role {
            SessionRole::Utility => None,
            _ => self.named_accounts(session, kind).await?,
        };
        Ok(match named {
            Some(accounts) => accounts,
            None => self
                .default_row(&session.owner, kind)
                .await?
                .into_iter()
                .collect(),
        })
    }

    /// The accounts of a kind a session's model grant names, in its order, leaving out those deleted since; `None`
    /// if it names none.
    pub async fn named_accounts(
        &self,
        session: &SessionContext,
        kind: &str,
    ) -> sqlx::Result<Option<Vec<CredentialRow>>> {
        let Some(ids) = session
            .grants
            .iter()
            .find(|g| sloppod_base::capabilities::account_kind(&g.capability) == Some(kind))
            .and_then(accounts)
        else {
            return Ok(None);
        };
        let ids: Vec<Uuid> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        let rows: Vec<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where owner = $1 and kind = $2 and id = any($3)"
        )))
        .bind(&session.owner)
        .bind(kind)
        .bind(&ids)
        .fetch_all(&self.db)
        .await?;
        Ok(Some(
            ids.iter()
                .filter_map(|id| rows.iter().find(|row| row.id == *id).cloned())
                .collect(),
        ))
    }

    /// One of the owner's credentials of a kind, by id.
    pub async fn owned(
        &self,
        owner: &str,
        kind: &str,
        id: &str,
    ) -> sqlx::Result<Option<CredentialRow>> {
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(None);
        };
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and owner = $2 and kind = $3"
        )))
        .bind(id)
        .bind(owner)
        .bind(kind)
        .fetch_optional(&self.db)
        .await
    }

    /// A credential's secret.
    pub fn reveal(&self, row: &CredentialRow) -> anyhow::Result<String> {
        self.vault.decrypt_string(&row.secret)
    }

    /// A ChatGPT login's access token and account id, refreshed first when it's about to expire. `None` if it was
    /// deleted meanwhile. A refresh the token endpoint refuses marks the login refused ([`Self::reject`]).
    pub async fn chatgpt(&self, login: &CredentialRow) -> anyhow::Result<Option<ChatGptTokens>> {
        let mut sent = None;
        let tokens = self.chatgpt_refreshed(login, &mut sent).await;
        if let Err(e) = &tokens
            && let Some(sent) = sent
            && is_refusal(&e.to_string())
        {
            self.keep_standing(login.id, &sent, Some(&e.to_string()))
                .await;
        }
        tokens
    }

    /// [`Self::chatgpt`]; `sent` is the sealed login whose refresh token went to the token endpoint, if one did.
    async fn chatgpt_refreshed(
        &self,
        login: &CredentialRow,
        sent: &mut Option<Vec<u8>>,
    ) -> anyhow::Result<Option<ChatGptTokens>> {
        let tokens: ChatGptTokens = serde_json::from_str(&self.reveal(login)?)?;
        if !tokens.expires_soon() {
            return Ok(Some(tokens));
        }
        // Across replicas, so a single-use refresh token is only ever spent once (ADR 38).
        let _refreshing = sloppod_base::locks::LOCKS
            .lock(&self.db, &format!("sloppod.chatgpt_refresh:{}", login.id))
            .await?;
        // Someone may have refreshed it while this waited for the lock.
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1"
        )))
        .bind(login.id)
        .fetch_optional(&self.db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let secret = self.vault.decrypt_string(&row.secret)?;
        let mut tokens: ChatGptTokens = serde_json::from_str(&secret)?;
        if !tokens.expires_soon() {
            return Ok(Some(tokens));
        }
        *sent = Some(row.secret.clone());
        let spent = tokens.refresh_token.clone();
        self.refresh_chatgpt_tokens(&mut tokens).await?;
        let sealed = self
            .vault
            .encrypt(serde_json::to_string(&tokens)?.as_bytes())?;
        // The old refresh token is spent now, so a login that isn't stored is lost until the user signs in again.
        let stored = match sqlx::query("update credentials set secret = $2 where id = $1")
            .bind(row.id)
            .bind(&sealed)
            .execute(&self.db)
            .await
        {
            Ok(stored) => stored,
            Err(e) => {
                tracing::error!(owner = %row.owner, credential = %row.id, error = %e, "storing a refreshed ChatGPT login; it will need signing in again");
                return Err(e.into());
            }
        };
        // Deleted while the refresh was out.
        if stored.rows_affected() == 0 {
            return Ok(None);
        }
        tracing::info!(owner = %row.owner, credential = %row.id, rotated = tokens.refresh_token != spent, "refreshed a ChatGPT login");
        Ok(Some(tokens))
    }

    /// Spends a ChatGPT login's refresh token with the token endpoint, for new tokens in `tokens`. An error that
    /// [`is_refusal`] counts as one if the endpoint refused it.
    async fn refresh_chatgpt_tokens(&self, tokens: &mut ChatGptTokens) -> anyhow::Result<()> {
        let response = self
            .http
            .post(&self.chatgpt_token_url)
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "client_id": CHATGPT_CLIENT_ID,
                "refresh_token": tokens.refresh_token,
            }))
            .send()
            .await?;
        let status = response.status();
        // The token endpoint refuses a refresh token that was revoked, used or expired with a 4xx (`invalid_grant`); anything
        // else (a 429, a 5xx) is passing, and the login still good.
        if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
            let refusal = refusal(response).await;
            anyhow::bail!(
                "the ChatGPT login was refused when refreshing it ({refusal}); sign in again with `codex login` and replace the credential"
            );
        }
        if !status.is_success() {
            // The body is only logged: the error is matched as a refusal ([`is_refusal`]), and this one is passing.
            let said = refusal(response).await;
            tracing::warn!(reply = %said, "refreshing a ChatGPT login failed");
            anyhow::bail!("refreshing the ChatGPT login failed ({status}); try again later");
        }
        let refreshed: Value = response
            .json()
            .await
            .map_err(|e| UnreadRefresh(e.to_string()))?;
        let field = |name: &str| refreshed[name].as_str().map(str::to_owned);
        if let Some(access) = field("access_token") {
            tokens.access_token = access;
        }
        if let Some(refresh) = field("refresh_token") {
            tokens.refresh_token = refresh;
        }
        if let Some(id) = field("id_token") {
            tokens.id_token = Some(id);
        }
        Ok(())
    }

    pub async fn github(&self, owner: &str) -> anyhow::Result<Arc<GitHubApp>> {
        let row = self
            .default_row(owner, GITHUB_APP)
            .await?
            .with_context(|| format!("{owner} has no GitHub App configured"))?;
        let mut cache = self.github.lock().await;
        if let Some((built_from, app)) = cache.get(&row.id)
            && *built_from == row.secret
        {
            return Ok(app.clone());
        }
        let key = self.vault.decrypt(&row.secret)?;
        let app = Arc::new(GitHubApp::with_api(
            &self.github_api,
            row.config("app_id").unwrap_or_default().to_owned(),
            &key,
        )?);
        cache.insert(row.id, (row.secret.clone(), app.clone()));
        Ok(app)
    }

    /// The client to act with on a repository (ADR 29): the owner's GitHub App, or, when the session's grant names one,
    /// one of the owner's GitHub tokens. A credential that's gone, or isn't the owner's token, is an error, never the App.
    pub async fn github_as(
        &self,
        owner: &str,
        credential: Option<&str>,
    ) -> anyhow::Result<Arc<GitHubApp>> {
        let Some(credential) = credential else {
            return self.github(owner).await;
        };
        let row = self
            .github_user(owner, credential)
            .await?
            .with_context(|| {
                format!("the GitHub token {credential} this session acts with is gone")
            })?;
        self.github_user_client(&row).await
    }

    /// The forge `repo` is on (ADR 40): GitHub acting as [`Credentials::github_as`] says, or a Forgejo as
    /// [`Credentials::forgejo_for`] does. A repository on another host is never looked for on GitHub.
    pub async fn forge_for(
        &self,
        owner: &str,
        repo: &str,
        credential: Option<&str>,
    ) -> anyhow::Result<Arc<dyn Forge>> {
        if is_hosted(repo) {
            return Ok(self.forgejo_for(owner, repo, credential).await?);
        }
        Ok(self.github_as(owner, credential).await?)
    }

    /// The Forgejo `repo` is on, acting with the owner's token its grant names (ADR 40). A token is only ever used on
    /// the host it was added for: one for another host is an error.
    pub async fn forgejo_for(
        &self,
        owner: &str,
        repo: &str,
        credential: Option<&str>,
    ) -> anyhow::Result<Arc<Forgejo>> {
        let host = RepoName::parse(repo)
            .and_then(|repo| repo.host)
            .with_context(|| format!("{repo} isn't on a Forgejo"))?;
        let credential = credential
            .with_context(|| format!("this session has no token to act on {repo} with"))?;
        let row = self
            .owned(owner, FORGEJO, credential)
            .await?
            .with_context(|| {
                format!("the token {credential} this session acts on {repo} with is gone")
            })?;
        let of = row.config("host").unwrap_or_default();
        if !of.eq_ignore_ascii_case(host) {
            anyhow::bail!("the token {} is for {of}, not {host}", row.name);
        }
        self.forgejo_client(&row).await
    }

    /// The client acting with a `forgejo` token row as read.
    pub async fn forgejo_client(&self, row: &CredentialRow) -> anyhow::Result<Arc<Forgejo>> {
        let mut cache = self.forgejo.lock().await;
        let (host, login) = (
            row.config("host").context("a Forgejo without its host")?,
            row.config("login").unwrap_or_default(),
        );
        // Its login too, which git's requests carry and a refresh can find renamed.
        if let Some((built_from, client)) = cache.get(&row.id)
            && *built_from == row.secret
            && client.login() == login
        {
            return Ok(client.clone());
        }
        let client = Arc::new(Forgejo::with_base(
            &self.forgejo_base(host),
            host,
            self.vault.decrypt_string(&row.secret)?,
            login.to_owned(),
        )?);
        cache.insert(row.id, (row.secret.clone(), client.clone()));
        Ok(client)
    }

    /// The client acting with a `github-user` token row as read: what a check of the row's config, such as its reach,
    /// holds for, even if the token was given a new secret since.
    pub async fn github_user_client(&self, row: &CredentialRow) -> anyhow::Result<Arc<GitHubApp>> {
        let mut cache = self.github.lock().await;
        if let Some((built_from, client)) = cache.get(&row.id)
            && *built_from == row.secret
        {
            return Ok(client.clone());
        }
        let token = self.vault.decrypt_string(&row.secret)?;
        let client = Arc::new(GitHubApp::for_user_with_api(
            &self.github_api,
            token,
            row.config("login").unwrap_or_default().to_owned(),
        )?);
        cache.insert(row.id, (row.secret.clone(), client.clone()));
        Ok(client)
    }

    /// One of the owner's credentials of any kind, by id, still sealed.
    pub async fn get(&self, owner: &str, id: Uuid) -> sqlx::Result<Option<CredentialRow>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and owner = $2"
        )))
        .bind(id)
        .bind(owner)
        .fetch_optional(&self.db)
        .await
    }

    /// One of the owner's `token` credentials, by id, with its secret.
    pub async fn token(
        &self,
        owner: &str,
        id: Uuid,
    ) -> anyhow::Result<Option<(CredentialRow, String)>> {
        let row: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select {COLUMNS} from credentials where id = $1 and owner = $2 and kind = $3"
        )))
        .bind(id)
        .bind(owner)
        .bind(TOKEN)
        .fetch_optional(&self.db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let secret = self.vault.decrypt_string(&row.secret)?;
        Ok(Some((row, secret)))
    }

    /// The owner's tokens for repositories, GitHub's and Forgejos', oldest first of each kind.
    pub async fn repository_tokens(&self, owner: &str) -> sqlx::Result<Vec<CredentialRow>> {
        Ok(self
            .list(owner)
            .await?
            .into_iter()
            .filter(CredentialRow::is_repository_token)
            .collect())
    }

    /// One of the owner's tokens for repositories, a GitHub's or a Forgejo's, by id. What then acts on a forge with it
    /// goes through [`Self::forge_for`], [`Self::github_as`] or [`Self::forgejo_for`], which hold it to its own.
    pub async fn repository_token(
        &self,
        owner: &str,
        id: &str,
    ) -> sqlx::Result<Option<CredentialRow>> {
        let Ok(id) = id.parse::<Uuid>() else {
            return Ok(None);
        };
        Ok(self
            .get(owner, id)
            .await?
            .filter(CredentialRow::is_repository_token))
    }

    /// One of the owner's GitHub tokens (`github-user`), by id; never a Forgejo's.
    pub async fn github_user(&self, owner: &str, id: &str) -> sqlx::Result<Option<CredentialRow>> {
        self.owned(owner, GITHUB_USER, id).await
    }

    /// Asks GitHub whose a `github-user` token is, when it expires and what it reaches, as the credential's config.
    async fn inspect_user_token(&self, token: &str) -> anyhow::Result<Result<Value, Invalid>> {
        Ok(
            match sloppod_github::inspect_user_token(&self.http, &self.github_api, token).await? {
                Ok(token) => Ok(serde_json::json!({
                    "login": token.login,
                    "user_id": token.user_id,
                    "expires_at": token.expires_at.map(|at| at.to_rfc3339()),
                    "repositories": token.repositories,
                    "writable": token.writable,
                    "more_repositories": token.more_repositories,
                    "checked_at": Utc::now().to_rfc3339(),
                })),
                Err(why) => Err(Invalid(why)),
            },
        )
    }

    /// Reads again from its forge what one of the owner's repository tokens reaches, and keeps it on the same
    /// credential, so the grants naming it see it. `None` if it isn't one of theirs; `Some(Err(_))` if the forge
    /// refuses the token, which leaves the credential as it was. A Forgejo's can be read for other `repositories` than
    /// the user named before, say after one was renamed; refusing those says nothing of the token's standing.
    pub async fn refresh_repository_token(
        &self,
        owner: &str,
        id: Uuid,
        repositories: Option<Value>,
    ) -> anyhow::Result<Option<Result<CredentialRow, Invalid>>> {
        self.refresh_repository_token_under(owner, id, repositories, None)
            .await
    }

    /// [`Credentials::refresh_repository_token`]; under `lease`, it keeps what it read only while the replica still holds
    /// the job, so a former holder can't write an older read over a newer holder's.
    async fn refresh_repository_token_under(
        &self,
        owner: &str,
        id: Uuid,
        repositories: Option<Value>,
        lease: Option<&sloppod_db::jobs::Lease>,
    ) -> anyhow::Result<Option<Result<CredentialRow, Invalid>>> {
        let Some(row) = self.repository_token(owner, &id.to_string()).await? else {
            return Ok(None);
        };
        let secret = self.vault.decrypt_string(&row.secret)?;
        let renamed = repositories.is_some();
        let config = match with_repositories(&row, repositories) {
            Ok(config) => config,
            Err(why) => return Ok(Some(Err(why))),
        };
        let inspected = match row.kind.as_str() {
            FORGEJO => self.inspect_forgejo(&config, &secret).await?,
            _ => self.inspect_user_token(&secret).await?,
        };
        if renamed && let Err(why) = inspected {
            return Ok(Some(Err(why)));
        }
        // What the forge said is kept, its standing with it, only while the replica still holds the job.
        let mut tx = self.db.begin().await?;
        if let Some(lease) = lease
            && !lease.fence(&mut tx).await?
        {
            return Ok(None);
        }
        let refused = inspected.as_ref().err().map(|why| why.0.as_str());
        let changed = set_standing(&mut *tx, id, &row.secret, refused).await?;
        let config = match inspected {
            Ok(config) => config,
            Err(why) => {
                tx.commit().await?;
                self.tell(changed);
                return Ok(Some(Err(why)));
            }
        };
        let updated: Option<CredentialRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "update credentials set config = $3 where id = $1 and owner = $2 and kind = $4 and secret = $5 \
             returning {COLUMNS}"
        )))
        .bind(id)
        .bind(owner)
        .bind(&config)
        .bind(&row.kind)
        .bind(&row.secret)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        self.tell(changed);
        // Given a new token meanwhile (`replace_secret`), whose reach was read with it: what this read was of the old one.
        if updated.is_none() {
            return Ok(self.repository_token(owner, &id.to_string()).await?.map(Ok));
        }
        Ok(updated.map(Ok))
    }

    /// Reads every owner's repository tokens' reach again ([`Credentials::refresh_repository_token`]), under the job's
    /// `lease`, so GraphQL's narrow-token rule (ADR 29) has a recent reach to trust ([`REACH_TRUSTED_FOR`]) and what a
    /// bot can push to is offered soon. A token its forge refuses, or one that can't be read, is logged and left as it
    /// was, and so stops counting as narrow once that passes. Says whether it could list them.
    pub async fn refresh_repository_tokens(&self, lease: &sloppod_db::jobs::Lease) -> bool {
        let mut tokens = Vec::new();
        for kind in REPOSITORY_TOKENS {
            match self.of_kind(kind).await {
                Ok(of_kind) => tokens.extend(of_kind),
                Err(e) => {
                    tracing::warn!(error = %e, %kind, "listing repository tokens to read their reach again");
                    return false;
                }
            }
        }
        for token in tokens {
            match lease.check().await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "checking the repository tokens job's lease");
                    return false;
                }
            }
            match self
                .refresh_repository_token_under(&token.owner, token.id, None, Some(lease))
                .await
            {
                Ok(Some(Ok(_)) | None) => {}
                Ok(Some(Err(why))) => {
                    tracing::info!(owner = %token.owner, credential = %token.id, kind = %token.kind, "a forge refused a token on reading its reach again: {why}");
                }
                Err(e) => {
                    tracing::warn!(owner = %token.owner, credential = %token.id, error = %e, "reading a token's reach again");
                }
            }
        }
        true
    }

    /// One of the owner's repository tokens, by id, with the repository it reaches that's `wanted`, if it does (see
    /// [`Credentials::reaching`]).
    pub async fn repository_token_reaching(
        &self,
        owner: &str,
        id: &str,
        wanted: &str,
    ) -> sqlx::Result<Option<(CredentialRow, Option<String>)>> {
        let Some(token) = self.repository_token(owner, id).await? else {
            return Ok(None);
        };
        Ok(Some(self.reaching(token, wanted).await))
    }

    /// `token`, with the repository it reaches that's `wanted` ([`token_reaches`]), if it does. One it doesn't is read
    /// again from its forge first, since it may have been widened there since it was read, unless it was read, or this
    /// replica tried to, within [`REACH_FRESH_FOR`]: a session naming a repository the token doesn't reach can't have
    /// the forge asked at every try, nor concurrent misses each ask. A failed read leaves the token as it was.
    pub async fn reaching(
        &self,
        token: CredentialRow,
        wanted: &str,
    ) -> (CredentialRow, Option<String>) {
        self.reaching_by(token, wanted, token_reaches).await
    }

    /// [`Credentials::reaching`], with what counts as reaching said by `reaches`.
    async fn reaching_by(
        &self,
        token: CredentialRow,
        wanted: &str,
        reaches: fn(&CredentialRow, &str) -> Option<String>,
    ) -> (CredentialRow, Option<String>) {
        if let Some(repo) = reaches(&token, wanted) {
            return (token, Some(repo));
        }
        let now = Utc::now();
        if !could_reach(&token, wanted) || reach_read_at(&token) > now - REACH_FRESH_FOR {
            return (token, None);
        }
        {
            let mut tries = self.reach_tries.lock().unwrap();
            if tries
                .get(&token.id)
                .is_some_and(|at| *at > now - REACH_FRESH_FOR)
            {
                return (token, None);
            }
            tries.retain(|_, at| *at > now - REACH_FRESH_FOR);
            tries.insert(token.id, now);
        }
        match self
            .refresh_repository_token(&token.owner, token.id, None)
            .await
        {
            Ok(Some(Ok(fresh))) => {
                let repo = reaches(&fresh, wanted);
                (fresh, repo)
            }
            Ok(Some(Err(why))) => {
                tracing::info!(credential = %token.id, kind = %token.kind, "a forge refused a token on reading its reach again: {why}");
                (token, None)
            }
            Ok(None) => (token, None),
            Err(e) => {
                tracing::warn!(credential = %token.id, "reading a token's reach again: {e:#}");
                (token, None)
            }
        }
    }

    pub async fn memini(
        &self,
        owner: &str,
    ) -> anyhow::Result<Option<(MeminiAdmin, CredentialRow)>> {
        let Some((row, key)) = self.secret(owner, MEMINI).await? else {
            return Ok(None);
        };
        let admin = MeminiAdmin::new(row.config("url").unwrap_or_default(), key)?;
        Ok(Some((admin, row)))
    }

    pub async fn put_session_secret(
        &self,
        session: Uuid,
        name: &str,
        secret: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "insert into session_secrets (session_id, name, secret) values ($1, $2, $3) \
             on conflict (session_id, name) do update set secret = excluded.secret",
        )
        .bind(session)
        .bind(name)
        .bind(self.vault.encrypt(secret.as_bytes())?)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    pub async fn session_secret(
        &self,
        session: Uuid,
        name: &str,
    ) -> anyhow::Result<Option<String>> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "select secret from session_secrets where session_id = $1 and name = $2",
        )
        .bind(session)
        .bind(name)
        .fetch_optional(&self.db)
        .await?;
        row.map(|(sealed,)| self.vault.decrypt_string(&sealed))
            .transpose()
    }

    pub async fn delete_session_secret(&self, session: Uuid, name: &str) -> sqlx::Result<()> {
        sqlx::query("delete from session_secrets where session_id = $1 and name = $2")
            .bind(session)
            .bind(name)
            .execute(&self.db)
            .await
            .map(|_| ())
    }
}

#[cfg(any(test, feature = "test-util"))]
impl Credentials {
    /// Stores `client` as one of the owner's GitHub credentials of `kind`, with `config`, without asking GitHub, the
    /// App as the default, and returns its id.
    pub async fn add_github_client(
        &self,
        owner: &str,
        kind: &str,
        config: Value,
        client: GitHubApp,
    ) -> Uuid {
        let id = self.add_row(owner, kind, config).await;
        self.github
            .lock()
            .await
            .insert(id, (Vec::new(), Arc::new(client)));
        id
    }

    /// A credential with no secret, whose client the caller puts in the cache.
    async fn add_row(&self, owner: &str, kind: &str, config: Value) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "insert into credentials (id, owner, kind, name, config, secret, is_default) \
             values ($1, $2, $3, $4, $5, '', $6)",
        )
        .bind(id)
        .bind(owner)
        .bind(kind)
        .bind(id.to_string())
        .bind(config)
        .bind(kind == GITHUB_APP)
        .execute(&self.db)
        .await
        .unwrap();
        id
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_refusal_says_what_the_provider_said() {
        assert_eq!(
            said(r#"{"error": {"message": "Your refresh token has already been used to generate a new access token.", "type": "invalid_request_error", "code": "refresh_token_reused"}}"#).as_deref(),
            Some("refresh_token_reused: Your refresh token has already been used to generate a new access token.")
        );
        assert_eq!(
            said(r#"{"error": "invalid_grant", "error_description": "The refresh token was revoked"}"#).as_deref(),
            Some("invalid_grant: The refresh token was revoked")
        );
        assert_eq!(
            said(r#"{"detail": "Could not parse your authentication token."}"#).as_deref(),
            Some("Could not parse your authentication token.")
        );
        assert_eq!(
            said("<html>\n  <body>Unauthorized</body>\n</html>").as_deref(),
            Some("<html> <body>Unauthorized</body> </html>")
        );
        assert_eq!(said("  \n"), None);
        let long = said(&"x".repeat(1000)).unwrap();
        assert_eq!(long.chars().count(), 301);
        assert!(long.ends_with('…'));
    }

    pub(super) async fn credentials(db: PgPool) -> Credentials {
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        Credentials::new(db, Vault::from_base64(&key).unwrap())
            .await
            .unwrap()
    }

    fn claude(name: &str) -> NewCredential {
        NewCredential {
            kind: CLAUDE.into(),
            name: name.into(),
            config: Default::default(),
            secret: "sk-test".into(),
        }
    }

    async fn add(credentials: &Credentials, owner: &str, new: NewCredential) -> CredentialRow {
        credentials.create(owner, new).await.unwrap().unwrap()
    }

    async fn session_with(db: &PgPool, owner: &str, grants: &[Grant]) -> Uuid {
        let id = Uuid::now_v7();
        sloppod_db::db::insert_session(
            db,
            sloppod_db::db::NewSessionRow {
                id,
                owner,
                title: "test",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: sloppod_protocol::api::SessionKind::Work,
                review: sloppod_protocol::api::ReviewPolicy::Off,
                model: None,
                repo: None,
                grants,
            },
        )
        .await
        .unwrap();
        id
    }

    async fn grant_of(db: &PgPool, session: Uuid, capability: &str) -> Grant {
        let row = sloppod_db::db::get_session(db, session)
            .await
            .unwrap()
            .unwrap();
        row.grants()
            .into_iter()
            .find(|g| g.capability == capability)
            .unwrap()
    }

    fn named(grant: &Grant) -> Vec<String> {
        accounts(grant)
            .unwrap_or_default()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_model_grant_names_every_account_default_first_and_keeps_them(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let personal = add(&credentials, "dev", claude("Personal")).await;
        let work = add(&credentials, "dev", claude("Work")).await;
        add(&credentials, "someone", claude("Theirs")).await;
        credentials.set_default("dev", work.id).await.unwrap();
        let repo = json!({"repo": "a/b", "access": "ro"});
        let session = session_with(
            &db,
            "dev",
            &[
                Grant::new("model", json!({})),
                Grant::new("codex", json!({})),
                Grant::new("repo", repo.clone()),
            ],
        )
        .await;
        let ids = [work.id.to_string(), personal.id.to_string()];
        assert_eq!(named(&grant_of(&db, session, "model").await), ids);
        // No ChatGPT login: nothing to name. A repository names a credential only when the owner picks one.
        assert!(
            grant_of(&db, session, "codex")
                .await
                .params
                .get("credentials")
                .is_none()
        );
        assert_eq!(grant_of(&db, session, "repo").await.params, repo);

        // Another default changes what new grants get, not what this one uses.
        credentials.set_default("dev", personal.id).await.unwrap();
        assert_eq!(named(&grant_of(&db, session, "model").await), ids);
        let later = session_with(&db, "dev", &[]).await;
        sloppod_db::db::add_grant(&db, later, &Grant::new("model", json!({})))
            .await
            .unwrap();
        assert_eq!(
            named(&grant_of(&db, later, "model").await),
            [personal.id.to_string(), work.id.to_string()]
        );
        // A grant that names its accounts, like a sub-session's copy of its parent's, keeps them.
        let child = session_with(
            &db,
            "dev",
            &[Grant::new(
                "model",
                json!({"credentials": [work.id.to_string()]}),
            )],
        )
        .await;
        assert_eq!(
            named(&grant_of(&db, child, "model").await),
            [work.id.to_string()]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_uses_the_first_account_its_grant_names_that_is_still_there(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let personal = add(&credentials, "dev", claude("Personal")).await;
        let work = add(&credentials, "dev", claude("Work")).await;
        let theirs = add(&credentials, "someone", claude("Theirs")).await;
        let context = |ids: &[Uuid], role: SessionRole| SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                json!({"credentials": ids.iter().map(Uuid::to_string).collect::<Vec<_>>()}),
            )],
            role,
        };
        let used = async |session: &SessionContext| match credentials
            .account(session, CLAUDE)
            .await
            .unwrap()
        {
            Account::Found(row) => Some(row.name),
            Account::Gone => Some("gone".into()),
            Account::None => None,
        };
        let session = context(&[work.id, personal.id], SessionRole::Work);
        assert_eq!(used(&session).await.as_deref(), Some("Work"));
        // The runtime's judgements use the default, whatever their grant says.
        let utility = context(&[work.id], SessionRole::Utility);
        assert_eq!(used(&utility).await.as_deref(), Some("Personal"));
        // Another owner's account is never used.
        assert_eq!(
            used(&context(&[theirs.id], SessionRole::Work))
                .await
                .as_deref(),
            Some("gone")
        );

        // Usage is kept under the account used.
        let account = match credentials.account(&session, CLAUDE).await.unwrap() {
            Account::Found(row) => row,
            _ => unreachable!(),
        };
        let observation = crate::quota::Observation {
            banked: None,
            observed_at: Utc::now(),
            limited: true,
            resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
            windows: Default::default(),
        };
        crate::quota::store(&db, account.id, &observation)
            .await
            .unwrap();
        let quotas = crate::quota::list(&db, "dev", Utc::now()).await.unwrap();
        assert_eq!(quotas.len(), 1);
        assert_eq!(
            (quotas[0].credential_id, quotas[0].limited),
            (work.id, true)
        );

        // Deleted, the next one is used; with none left, the grant is refused rather than given the default.
        credentials.delete("dev", work.id).await.unwrap();
        assert_eq!(used(&session).await.as_deref(), Some("Personal"));
        add(&credentials, "dev", claude("Another")).await;
        credentials.delete("dev", personal.id).await.unwrap();
        assert_eq!(used(&session).await.as_deref(), Some("gone"));
        // A grant made before the owner had an account uses the default.
        let unnamed = SessionContext {
            grants: vec![Grant::new("model", json!({}))],
            ..session.clone()
        };
        assert_eq!(used(&unnamed).await.as_deref(), Some("Another"));
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_moves_to_the_next_account_while_one_is_at_its_limit(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let work = add(&credentials, "dev", claude("Work")).await;
        let personal = add(&credentials, "dev", claude("Personal")).await;
        let session = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
            )],
            role: SessionRole::Work,
        };
        let used = async || match credentials.account(&session, CLAUDE).await.unwrap() {
            Account::Found(row) => row.name,
            _ => unreachable!(),
        };
        let limit = async |id: Uuid, minutes: i64| {
            let observation = crate::quota::Observation {
                banked: None,
                observed_at: Utc::now(),
                limited: true,
                resets_at: Some(Utc::now() + chrono::Duration::minutes(minutes)),
                windows: Default::default(),
            };
            crate::quota::store(&db, id, &observation).await.unwrap();
        };
        assert_eq!(used().await, "Work");
        limit(work.id, 60).await;
        assert_eq!(used().await, "Personal");
        // With every account limited, the first is used; requests on it are refused until a reset.
        limit(personal.id, 30).await;
        assert_eq!(used().await, "Work");
        // A limit whose reset has passed is over, and the first account is used again.
        let over = crate::quota::Observation {
            banked: None,
            observed_at: Utc::now(),
            limited: true,
            resets_at: Some(Utc::now() - chrono::Duration::minutes(1)),
            windows: Default::default(),
        };
        crate::quota::store(&db, work.id, &over).await.unwrap();
        assert_eq!(used().await, "Work");
        assert!(
            !crate::quota::is_limited(&db, work.id, Utc::now())
                .await
                .unwrap()
        );
        assert!(
            crate::quota::is_limited(&db, personal.id, Utc::now())
                .await
                .unwrap()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_limit_with_no_known_reset_is_tried_again_after_a_while(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let work = add(&credentials, "dev", claude("Work")).await;
        let personal = add(&credentials, "dev", claude("Personal")).await;
        let session = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
            )],
            role: SessionRole::Work,
        };
        let used = async || match credentials.account(&session, CLAUDE).await.unwrap() {
            Account::Found(row) => row.name,
            _ => unreachable!(),
        };
        let reported = |minutes_ago: i64| crate::quota::Observation {
            banked: None,
            observed_at: Utc::now() - chrono::Duration::minutes(minutes_ago),
            limited: true,
            resets_at: None,
            windows: Default::default(),
        };
        crate::quota::store(&db, work.id, &reported(10))
            .await
            .unwrap();
        assert_eq!(used().await, "Personal");
        sqlx::query("delete from credential_quotas")
            .execute(&db)
            .await
            .unwrap();
        crate::quota::store(&db, work.id, &reported(31))
            .await
            .unwrap();
        assert_eq!(used().await, "Work");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_report_is_kept_against_the_account_attached_when_it_came(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let work = add(&credentials, "dev", claude("Work")).await;
        let personal = add(&credentials, "dev", claude("Personal")).await;
        let session = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
            )],
            role: SessionRole::Work,
        };
        credentials.attach(&session, CLAUDE).await.unwrap();
        // Work's report arrives; before it's handled, Work's turn fails and the session falls back to Personal, on
        // another replica.
        let received = Utc::now();
        crate::quota::mark_limited(&db, work.id, None, Utc::now())
            .await
            .unwrap();
        // Several requests make the switch at once, as concurrent model requests do.
        let other = std::sync::Arc::new(self::credentials(db.clone()).await);
        let switches: Vec<_> = (0..8)
            .map(|_| {
                let (other, session) = (other.clone(), session.clone());
                tokio::spawn(async move { other.attach(&session, CLAUDE).await.unwrap() })
            })
            .collect();
        for switch in switches {
            switch.await.unwrap();
        }
        let arrived = credentials
            .attached_as_of("s", CLAUDE, received)
            .await
            .unwrap();
        let name = |row: Option<CredentialRow>| row.map(|r| r.name);
        assert_eq!(
            name(credentials.used(&session, CLAUDE).await.unwrap()).as_deref(),
            Some("Personal")
        );
        let reported = credentials
            .used_as_of(&session, CLAUDE, arrived)
            .await
            .unwrap();
        assert_eq!(name(reported).as_deref(), Some("Work"));
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_account_attached_on_one_replica_is_the_one_another_reads(db: PgPool) {
        // The authorizer that attaches runs on whichever replica Envoy picked; the session's owner reads (ADR 38).
        let (authorizer, owner) = (credentials(db.clone()).await, credentials(db.clone()).await);
        let work = add(&owner, "dev", claude("Work")).await;
        let personal = add(&owner, "dev", claude("Personal")).await;
        let session = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
            )],
            role: SessionRole::Work,
        };
        let name = |row: Option<CredentialRow>| row.map(|r| r.name);
        owner.attach(&session, CLAUDE).await.unwrap();
        crate::quota::mark_limited(&db, work.id, None, Utc::now())
            .await
            .unwrap();
        authorizer.attach(&session, CLAUDE).await.unwrap();
        let attached_at = || async {
            sqlx::query_scalar::<_, DateTime<Utc>>(
                "select attached_at from session_attached_accounts where session_id = 's'",
            )
            .fetch_one(&db)
            .await
            .unwrap()
        };
        let first = attached_at().await;
        authorizer.attach(&session, CLAUDE).await.unwrap();
        assert_eq!(
            attached_at().await,
            first,
            "the same account again isn't written"
        );
        // Work's limit is lifted, so it would be chosen now, but Personal is the one the session's requests last used.
        sqlx::query("delete from credential_quotas")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            name(owner.used(&session, CLAUDE).await.unwrap()).as_deref(),
            Some("Personal")
        );
        owner.attach(&session, CLAUDE).await.unwrap();
        assert_eq!(
            name(authorizer.used(&session, CLAUDE).await.unwrap()).as_deref(),
            Some("Work")
        );
    }
    async fn defaults(credentials: &Credentials) -> Vec<String> {
        let rows = credentials.list("dev").await.unwrap();
        rows.into_iter()
            .filter(|r| r.is_default)
            .map(|r| r.name)
            .collect()
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_github_token_s_reach_is_read_again_when_it_misses(db: PgPool) {
        let api = sloppod_github::tests::user_github(3).await;
        // Another replica, which hasn't tried to read it.
        let other = credentials(db.clone())
            .await
            .with_github_api(Some(api.clone()));
        let credentials = credentials(db.clone()).await.with_github_api(Some(api));
        let token = credentials
            .create(
                "dev",
                NewCredential {
                    kind: GITHUB_USER.into(),
                    name: "mine".into(),
                    config: Default::default(),
                    secret: "github_pat_good".into(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.config["repositories"].as_array().unwrap().len(), 3);
        // As if it was read before octo/r1 and octo/r2 were added to it on GitHub.
        let narrow = async |read_ago: chrono::TimeDelta| {
            sqlx::query(
                "update credentials set config = config || jsonb_build_object('repositories', \
                 jsonb_build_array('octo/r0'), 'checked_at', $2::text) where id = $1",
            )
            .bind(token.id)
            .bind((Utc::now() - read_ago).to_rfc3339())
            .execute(&db)
            .await
            .unwrap();
        };
        let id = token.id.to_string();

        narrow(chrono::TimeDelta::minutes(5)).await;
        let (fresh, reached) = credentials
            .repository_token_reaching("dev", &id, "octo/R2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reached.as_deref(), Some("octo/r2"));
        assert_eq!(
            fresh.id, token.id,
            "kept in place, so its grants still name it"
        );
        assert_eq!(fresh.config["repositories"].as_array().unwrap().len(), 3);
        assert_eq!(fresh.config["login"], "octo");

        // Read within the last minute: a miss is trusted, rather than GitHub asked at every try.
        narrow(chrono::TimeDelta::seconds(10)).await;
        let (_, reached) = other
            .repository_token_reaching("dev", &id, "octo/r2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reached, None);

        narrow(chrono::TimeDelta::minutes(5)).await;
        let (_, reached) = credentials
            .repository_token_reaching("dev", &id, "octo/r2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reached, None,
            "not read again: this replica tried within the minute, though nothing records it on the token"
        );

        assert!(
            credentials
                .refresh_repository_token("other", token.id, None)
                .await
                .unwrap()
                .is_none(),
            "not another owner's"
        );
        let refreshed = credentials
            .refresh_repository_token("dev", token.id, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.config["repositories"].as_array().unwrap().len(),
            3
        );

        // A token GitHub refuses now is left as it was.
        sqlx::query("update credentials set secret = $2 where id = $1")
            .bind(token.id)
            .bind(credentials.vault.encrypt(b"github_pat_revoked").unwrap())
            .execute(&db)
            .await
            .unwrap();
        assert!(
            credentials
                .refresh_repository_token("dev", token.id, None)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        let kept = credentials.get("dev", token.id).await.unwrap().unwrap();
        assert_eq!(
            kept.config["repositories"],
            refreshed.config["repositories"]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn every_github_token_s_reach_is_read_again_under_the_job_s_lease(db: PgPool) {
        use sloppod_db::jobs::{Job, Lease};
        let api = sloppod_github::tests::user_github(3).await;
        let credentials = credentials(db.clone()).await.with_github_api(Some(api));
        let mut tokens = Vec::new();
        for owner in ["dev", "other"] {
            let token = credentials
                .create(
                    owner,
                    NewCredential {
                        kind: GITHUB_USER.into(),
                        name: "mine".into(),
                        config: Default::default(),
                        secret: "github_pat_good".into(),
                    },
                )
                .await
                .unwrap()
                .unwrap();
            // As if it was read before octo/r1 and octo/r2 were added to it on GitHub.
            sqlx::query(
                "update credentials set config = config || '{\"repositories\": [\"octo/r0\"]}' \
                 where id = $1",
            )
            .bind(token.id)
            .execute(&db)
            .await
            .unwrap();
            tokens.push(token);
        }
        // Revoked on GitHub since: left as it was, and the others are still read.
        sqlx::query("update credentials set secret = $2 where id = $1")
            .bind(tokens[0].id)
            .bind(credentials.vault.encrypt(b"github_pat_revoked").unwrap())
            .execute(&db)
            .await
            .unwrap();
        let replica = Uuid::now_v7();
        sloppod_db::replicas::register(&db, replica, None)
            .await
            .unwrap();
        let lease = Lease::take(&db, replica, Job::GithubTokens).await.unwrap();

        assert!(credentials.refresh_repository_tokens(&lease).await);
        let reach = async |token: &CredentialRow| {
            let row = credentials
                .get(&token.owner, token.id)
                .await
                .unwrap()
                .unwrap();
            row.config["repositories"].as_array().unwrap().len()
        };
        assert_eq!(reach(&tokens[0]).await, 1);
        assert_eq!(reach(&tokens[1]).await, 3);
        // The revoked one is kept as refused, and a new token in its place mends it.
        let row = async |token: &CredentialRow| credentials.get(&token.owner, token.id).await;
        assert!(
            rejected(&row(&tokens[0]).await.unwrap().unwrap())
                .is_some_and(|r| r.reason.contains("GitHub refused"))
        );
        assert!(rejected(&row(&tokens[1]).await.unwrap().unwrap()).is_none());
        // Another replica acting with it caches a client built from the revoked token.
        let other = super::tests::credentials(db.clone())
            .await
            .with_github_api(Some(sloppod_github::tests::user_github(3).await));
        let id = tokens[0].id.to_string();
        let before = other.github_as("dev", Some(&id)).await.unwrap();
        assert_eq!(
            before.token_for("octo/r0").await.unwrap(),
            "github_pat_revoked"
        );

        // A new token of the same GitHub user mends it in place, with its reach read with it.
        let replaced = credentials
            .replace_secret("dev", tokens[0].id, "github_pat_good", false, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(replaced.id, tokens[0].id);
        assert!(rejected(&replaced).is_none());
        assert_eq!(replaced.config["repositories"].as_array().unwrap().len(), 3);
        // The other replica builds its client again from the new token.
        let after = other.github_as("dev", Some(&id)).await.unwrap();
        assert_eq!(after.token_for("octo/r0").await.unwrap(), "github_pat_good");

        // Another GitHub user's token isn't: the grants naming it chose to act as its user (ADR 29).
        sqlx::query(
            "update credentials set config = config || '{\"login\": \"ada\", \"user_id\": 1}' where id = $1",
        )
        .bind(tokens[0].id)
        .execute(&db)
        .await
        .unwrap();
        let refused = credentials
            .replace_secret("dev", tokens[0].id, "github_pat_good", false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(refused, Err(NotReplaced::Invalid(Invalid(why))) if why.contains("another GitHub user's (octo)"))
        );
        // The same user, renamed since: told by GitHub's number for them, not the login.
        sqlx::query("update credentials set config = config || '{\"login\": \"octo-was\", \"user_id\": 583231}' where id = $1")
            .bind(tokens[0].id)
            .execute(&db)
            .await
            .unwrap();
        let renamed = credentials
            .replace_secret("dev", tokens[0].id, "github_pat_good", false, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(renamed.config["login"], "octo");
    }

    /// A fake ChatGPT token endpoint: `good` is refreshed into `fresh`, any other refresh token refused.
    async fn chatgpt_token_endpoint() -> String {
        use axum::routing::post;
        let router = axum::Router::new().route(
            "/oauth/token",
            post(|axum::Json(body): axum::Json<Value>| async move {
                if body["refresh_token"] == "busy" {
                    return Err((
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        r#"{"error": {"code": "token_revoked"}}"#,
                    ));
                }
                if body["refresh_token"] != "good" {
                    return Err((axum::http::StatusCode::BAD_REQUEST, "invalid_grant"));
                }
                Ok(axum::Json(
                    json!({"access_token": "a-fresh", "refresh_token": "fresh"}),
                ))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        url
    }

    fn auth_json(account: &str, refresh: &str) -> String {
        json!({"tokens": {"access_token": "a", "refresh_token": refresh, "account_id": account}})
            .to_string()
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_token_endpoint_that_is_down_refuses_nothing_whatever_its_body_says(db: PgPool) {
        let credentials = credentials(db)
            .await
            .with_chatgpt_token_url(chatgpt_token_endpoint().await);
        let login = add(
            &credentials,
            "dev",
            NewCredential {
                kind: CHATGPT.into(),
                name: "review".into(),
                config: Default::default(),
                secret: auth_json("acct-1", "spent"),
            },
        )
        .await;
        // A 503 is passing even with `token_revoked` in its body: the login is kept unchecked.
        let kept = credentials
            .replace_secret("dev", login.id, &auth_json("acct-1", "busy"), false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(kept.is_ok(), "{kept:?}");
        assert!(rejected(&credentials.get("dev", login.id).await.unwrap().unwrap()).is_none());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_chatgpt_login_is_signed_in_to_again_in_place_once_it_refreshes(db: PgPool) {
        let credentials = credentials(db)
            .await
            .with_chatgpt_token_url(chatgpt_token_endpoint().await);
        let login = add(
            &credentials,
            "dev",
            NewCredential {
                kind: CHATGPT.into(),
                name: "review".into(),
                config: Default::default(),
                secret: auth_json("acct-1", "spent"),
            },
        )
        .await;
        credentials
            .reject(login.id, &login.secret, "refused when refreshing it")
            .await
            .unwrap();

        // One that's dead already isn't kept.
        let dead = credentials
            .replace_secret("dev", login.id, &auth_json("acct-1", "used"), false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(&dead, Err(NotReplaced::Invalid(Invalid(why))) if why.contains("invalid_grant")),
            "{dead:?}"
        );
        assert!(
            matches!(dead, Err(NotReplaced::Invalid(Invalid(why))) if why.contains("ChatGPT refused"))
        );
        // Another account, only once the owner says so.
        let other = credentials
            .replace_secret("dev", login.id, &auth_json("acct-2", "good"), false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(other, Err(NotReplaced::OtherAccount(why)) if why.contains("acct-2")));
        assert!(rejected(&credentials.get("dev", login.id).await.unwrap().unwrap()).is_some());

        let replaced = credentials
            .replace_secret("dev", login.id, &auth_json("acct-1", "good"), false, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!((replaced.id, replaced.is_default), (login.id, true));
        assert!(rejected(&replaced).is_none());
        // Kept as refreshed: the refresh token it was given is spent.
        let tokens: ChatGptTokens =
            serde_json::from_str(&credentials.reveal(&replaced).unwrap()).unwrap();
        assert_eq!(
            (tokens.refresh_token.as_str(), tokens.account_id.as_str()),
            ("fresh", "acct-1")
        );

        let moved = credentials
            .replace_secret("dev", login.id, &auth_json("acct-2", "good"), true, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(moved.config["account_id"], "acct-2");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn every_kind_but_an_oauth_sign_in_takes_a_new_secret_in_place(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let endpoint = add(
            &credentials,
            "dev",
            NewCredential {
                kind: ENDPOINT.into(),
                name: "litellm".into(),
                config: serde_json::from_value(
                    json!({"url": "http://litellm:4000", "models": "qwen3-coder"}),
                )
                .unwrap(),
                secret: "old-key".into(),
            },
        )
        .await;
        let replaced = credentials
            .replace_secret("dev", endpoint.id, "new-key", false, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(credentials.reveal(&replaced).unwrap(), "new-key");
        assert_eq!(
            (&replaced.config["url"], &replaced.config["models"]),
            (&endpoint.config["url"], &endpoint.config["models"])
        );

        // A GitHub App keeps its app_id, and its new key has to parse.
        let app = Uuid::now_v7();
        sqlx::query(
            "insert into credentials (id, owner, kind, name, config, secret) values ($1, 'dev', 'github-app', 'app', '{\"app_id\": \"123\"}', '')",
        )
        .bind(app)
        .execute(&db)
        .await
        .unwrap();
        let bad_key = credentials
            .replace_secret("dev", app, "not a key", false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(bad_key, Err(NotReplaced::Invalid(Invalid(why))) if why.contains("private key"))
        );

        sqlx::query(
            "insert into credentials (id, owner, kind, name, config, secret) values ($1, 'dev', 'oauth', 'mcp', '{}', '')",
        )
        .bind(Uuid::nil())
        .execute(&db)
        .await
        .unwrap();
        let oauth = credentials
            .replace_secret("dev", Uuid::nil(), "x", false, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(oauth, Err(NotReplaced::Invalid(Invalid(why))) if why.contains("signing in"))
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_refused_credential_is_told_once_and_cleared_when_it_works_again(db: PgPool) {
        let credentials = credentials(db).await;
        let mut standing = credentials.standing();
        let account = add(&credentials, "dev", claude("work")).await;
        assert!(account.to_api().rejected.is_none());
        let sent = account.secret.as_slice();

        // What was said of a secret it no longer has isn't about it.
        assert!(
            !credentials
                .reject(account.id, b"older", "401")
                .await
                .unwrap()
        );
        assert!(
            credentials
                .reject(account.id, sent, "API Error: 401 authentication_error")
                .await
                .unwrap()
        );
        // Refused again: nothing new to tell, and the first refusal is the one kept.
        assert!(
            !credentials
                .reject(account.id, sent, "a later 401")
                .await
                .unwrap()
        );
        let told = standing.try_recv().unwrap();
        assert_eq!((told.id, told.owner.as_str()), (account.id, "dev"));
        assert!(
            told.rejected
                .unwrap()
                .reason
                .contains("authentication_error")
        );
        assert!(standing.try_recv().is_err());

        let row = credentials.get("dev", account.id).await.unwrap().unwrap();
        let api = row.to_api();
        assert!(
            api.rejected
                .unwrap()
                .reason
                .contains("authentication_error")
        );
        // Shown on its own, not in the config.
        assert!(api.config.get(REJECTED).is_none());
        assert_eq!(credentials.rejected("dev").await.unwrap().len(), 1);
        assert!(credentials.rejected("other").await.unwrap().is_empty());

        assert!(!credentials.accept(account.id, b"older").await.unwrap());
        assert!(credentials.accept(account.id, sent).await.unwrap());
        assert!(!credentials.accept(account.id, sent).await.unwrap());
        assert!(standing.try_recv().unwrap().rejected.is_none());
        assert!(credentials.rejected("dev").await.unwrap().is_empty());

        // A new secret mends one, and keeps its id for the grants that name it.
        credentials
            .reject(account.id, sent, "invalid x-api-key")
            .await
            .unwrap();
        let replaced = credentials
            .replace_secret("dev", account.id, "sk-new", false, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(replaced.id, account.id);
        assert!(rejected(&replaced).is_none());
        assert_eq!(credentials.reveal(&replaced).unwrap(), "sk-new");
        // What a session says of its requests around a replacement counts for neither secret.
        assert!(replaced_since(&replaced, Utc::now()));
        assert!(!replaced_since(
            &replaced,
            Utc::now() + chrono::TimeDelta::minutes(6)
        ));
        assert!(!replaced_since(&account, Utc::now()));
        // A refusal of the old secret that comes after doesn't mark the new one.
        assert!(
            !credentials
                .reject(account.id, sent, "invalid x-api-key")
                .await
                .unwrap()
        );
        assert!(
            credentials
                .replace_secret("other", account.id, "sk-x", false, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            credentials
                .replace_secret("dev", account.id, " ", false, None)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn tells_a_provider_refusing_an_account_from_other_failures() {
        for refused in [
            "API Error: 401 {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"invalid x-api-key\"}}",
            "Failed to authenticate. API Error: 401 {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"OAuth token has expired.\"}}",
            "unexpected status 401 Unauthorized: {\"detail\":\"Could not parse your authentication token\"}",
            "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
            "unexpected status 503 Service Unavailable: sloppod: the chatgpt.com policy failed: the ChatGPT login was refused when refreshing it (400 Bad Request); sign in again with `codex login` and replace the credential",
        ] {
            assert!(is_refusal(refused), "{refused}");
        }
        for passing in [
            "Internal error: API Error: 529 Overloaded",
            "unexpected status 503 Service Unavailable",
            "Internal error: You've hit your limit · resets 3pm (UTC)",
            "refreshing the ChatGPT login failed (503 Service Unavailable); try again later",
            // sloppod's own refusals aren't the provider's.
            "unexpected status 403 Forbidden: sloppod: dev has no ChatGPT login configured; add one in sloppod's settings.",
            "API Error: 403 sloppod: this session has no model access.",
        ] {
            assert!(!is_refusal(passing), "{passing}");
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_grant_s_github_token_is_used_as_it_is_and_never_swapped_for_the_app(db: PgPool) {
        let credentials = credentials(db.clone()).await;
        let id = Uuid::now_v7();
        let sealed = credentials.vault.encrypt(b"github_pat_x").unwrap();
        sqlx::query(
            "insert into credentials (id, owner, kind, name, config, secret, is_default) \
             values ($1, 'dev', $2, 'mine', '{\"login\": \"dev\"}', $3, true)",
        )
        .bind(id)
        .bind(GITHUB_USER)
        .bind(&sealed)
        .execute(&db)
        .await
        .unwrap();
        let id = id.to_string();

        // Without a GitHub App configured, as on a repository only the token reaches.
        let client = credentials.github_as("dev", Some(&id)).await.unwrap();
        assert_eq!(client.user_login(), Some("dev"));
        assert_eq!(
            client.token_for("dev/private").await.unwrap(),
            "github_pat_x"
        );
        assert!(
            credentials.github_as("dev", None).await.is_err(),
            "no App to fall back to"
        );
        assert!(
            credentials.github_as("other", Some(&id)).await.is_err(),
            "not another owner's"
        );
        assert!(
            credentials
                .github_as("dev", Some("nonsense"))
                .await
                .is_err()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_endpoint_needs_its_url_and_models(db: PgPool) {
        let credentials = credentials(db).await;
        let endpoint = |url: &str, models: Value| {
            let mut config = serde_json::Map::new();
            config.insert("url".into(), json!(url));
            config.insert("models".into(), models);
            NewCredential {
                kind: ENDPOINT.into(),
                name: format!("e{}", url.len()),
                config,
                secret: "sk-key".into(),
            }
        };
        for (url, models, why) in [
            ("litellm:4000", json!("qwen3"), "base URL"),
            ("ftp://litellm", json!("qwen3"), "base URL"),
            (
                "http://user:pw@litellm:4000",
                json!("qwen3"),
                "username or password",
            ),
            ("http://litellm:4000", json!(" , "), "at least one model"),
        ] {
            let refused = credentials
                .create("dev", endpoint(url, models))
                .await
                .unwrap()
                .unwrap_err();
            assert!(refused.0.contains(why), "{url}: {}", refused.0);
        }
        let row = credentials
            .create(
                "dev",
                endpoint(
                    "http://litellm.ai.svc.cluster.local:4000/",
                    json!("qwen3-coder, glm-5 qwen3-coder"),
                ),
            )
            .await
            .unwrap()
            .unwrap();
        // Kept as given, each model once; the key is the secret, never in the config.
        assert_eq!(
            row.config,
            json!({"url": "http://litellm.ai.svc.cluster.local:4000", "models": ["qwen3-coder", "glm-5"]})
        );
        assert_eq!(credentials.reveal(&row).unwrap(), "sk-key");

        // Context windows, optional, name its models with a number of tokens.
        let with_windows = |windows: &str| {
            let mut new = endpoint("http://litellm:4000", json!("deepseek-v4, glm-5"));
            new.config.insert("context_windows".into(), json!(windows));
            new
        };
        for (windows, why) in [
            ("qwen3=131072", "isn't one of the endpoint's models"),
            ("glm-5", "number of tokens"),
            ("glm-5=lots", "number of tokens"),
            ("glm-5=12", "at least 1000"),
        ] {
            let refused = credentials
                .create("dev", with_windows(windows))
                .await
                .unwrap()
                .unwrap_err();
            assert!(refused.0.contains(why), "{windows}: {}", refused.0);
        }
        let row = credentials
            .create("dev", with_windows("deepseek-v4=1000000"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.config["context_windows"],
            json!({"deepseek-v4": 1000000})
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_github_user_token_has_to_be_fine_grained(db: PgPool) {
        let credentials = credentials(db).await;
        for (secret, why) in [
            ("ghp_0123456789abcdef", "classic token"),
            ("gho_0123456789abcdef", "starts with github_pat_"),
        ] {
            let new = NewCredential {
                kind: GITHUB_USER.into(),
                name: "me".into(),
                config: Default::default(),
                secret: secret.into(),
            };
            let refused = credentials.create("dev", new).await.unwrap().unwrap_err();
            assert!(refused.0.contains(why), "{secret}: {}", refused.0);
        }
        assert!(credentials.list("dev").await.unwrap().is_empty());
        assert_eq!(user_token_shape("github_pat_11ABC"), Ok(()));
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn two_first_credentials_at_once_leave_one_default(db: PgPool) {
        let credentials = credentials(db).await;
        let (a, b) = tokio::join!(
            credentials.create("dev", claude("a")),
            credentials.create("dev", claude("b"))
        );
        assert!(a.unwrap().is_ok() && b.unwrap().is_ok());
        assert_eq!(defaults(&credentials).await.len(), 1);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn deleting_the_default_while_another_is_chosen_leaves_one_default(db: PgPool) {
        let credentials = credentials(db).await;
        let x = credentials
            .create("dev", claude("x"))
            .await
            .unwrap()
            .unwrap();
        credentials
            .create("dev", claude("z"))
            .await
            .unwrap()
            .unwrap();
        let y = credentials
            .create("dev", claude("y"))
            .await
            .unwrap()
            .unwrap();
        let (deleted, chosen) = tokio::join!(
            credentials.delete("dev", x.id),
            credentials.set_default("dev", y.id)
        );
        assert!(deleted.unwrap());
        assert!(chosen.unwrap().is_some());
        assert_eq!(defaults(&credentials).await.len(), 1);

        // Deleting the default promotes one of the rest.
        let rows = credentials.list("dev").await.unwrap();
        let default = rows.iter().find(|r| r.is_default).unwrap();
        assert!(credentials.delete("dev", default.id).await.unwrap());
        assert_eq!(defaults(&credentials).await.len(), 1);
    }
}

#[cfg(test)]
mod url_tests {
    use super::*;

    #[test]
    fn memini_urls_carry_no_credentials() {
        assert!(!has_userinfo("https://memini.example"));
        assert!(has_userinfo("https://admin@memini.example"));
        assert!(has_userinfo("https://admin:key@memini.example"));
    }
}
