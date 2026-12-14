//! Capabilities an owner defines themselves (ADR 2, 2026-10-29). So far that's an MCP server: the runtime serves it
//! to the sessions granted it, at `/servers/<name>`, with the definition's credential attached on the way, so the
//! token never enters the pod. Sloppod doesn't know or care what the server does. A built-in that's an MCP server
//! (`docs`) is served the same way, from its URL in `capabilities.rs`, with no credential.

use std::net::SocketAddr;

use anyhow::Context;
use axum::Json;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sloppod_contracts::{Grant, ServerState};
use sloppod_protocol::api::{AddOfferedServer, DefinitionSource, DefinitionUpdate};
use sqlx::PgPool;
use sqlx::types::Json as Jsonb;
use uuid::Uuid;

use crate::api::{ApiError, ErrorKind};
use crate::sources::Sources;
use crate::{AppState, db};

/// Where sessions reach their definitions' servers, on the sessions port.
pub const PREFIX: &str = "/servers";

/// The largest request body forwarded to a server.
const MAX_BODY: usize = 8 << 20;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Definition {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub mcp_url: String,
    pub credential_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    /// The object it was added from (#405), whose current URL it's served at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Jsonb<DefinitionSource>>,
    /// For a sourced one, as the API shows it: whether its object is available now.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct NewDefinition {
    pub name: String,
    pub description: String,
    pub mcp_url: String,
    #[serde(default)]
    pub credential_id: Option<Uuid>,
}

const COLUMNS: &str = "id, name, description, mcp_url, credential_id, created_at, source";

/// Why a definition can't be made, for a `400`.
pub fn invalid(new: &NewDefinition) -> Option<String> {
    invalid_naming(&new.name, &new.description).or_else(|| invalid_url(&new.mcp_url))
}

/// Why a definition can't have this name and description, typed or added from a source.
pub fn invalid_naming(name: &str, description: &str) -> Option<String> {
    let well_formed = (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !well_formed {
        return Some(
            "a name is 1 to 32 lowercase letters, digits and dashes, starting with a letter".into(),
        );
    }
    if crate::capabilities::reserved(name) {
        return Some(format!("{name} is a built-in capability's name"));
    }
    invalid_description(description)
}

/// An object's name as a definition's: lowercase letters, digits and dashes, starting with a letter, up to 32. None
/// when that leaves nothing, or a name no definition can take.
pub fn suggested_name(name: &str) -> Option<String> {
    let mut suggested = String::new();
    for c in name.to_ascii_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' | '-' => suggested.push(c),
            _ if !suggested.ends_with('-') => suggested.push('-'),
            _ => {}
        }
    }
    let suggested: String = suggested
        .trim_start_matches(|c: char| !c.is_ascii_lowercase())
        .chars()
        .take(32)
        .collect();
    let suggested = suggested.trim_end_matches('-').to_owned();
    invalid_naming(&suggested, "-")
        .is_none()
        .then_some(suggested)
}

fn invalid_description(description: &str) -> Option<String> {
    description
        .trim()
        .is_empty()
        .then(|| "say what it's for in a description: the agent and the grants list show it".into())
}

/// Why a server's URL won't do: typed by its owner, or where its source says it is now.
pub fn invalid_url(url: &str) -> Option<String> {
    match reqwest::Url::parse(url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            if !url.username().is_empty() || url.password().is_some() {
                return Some("put a credential on the definition rather than in its URL".into());
            }
            None
        }
        _ => Some("mcp_url is the server's http(s) URL".into()),
    }
}

pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Definition>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from capability_definitions where owner = $1 order by name"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn named(db: &PgPool, owner: &str, name: &str) -> sqlx::Result<Option<Definition>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from capability_definitions where owner = $1 and name = $2"
    )))
    .bind(owner)
    .bind(name)
    .fetch_optional(db)
    .await
}

/// One of the owner's definitions, by id.
pub async fn get(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Definition>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from capability_definitions where id = $1 and owner = $2"
    )))
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await
}

/// Where a definition's server is now: its own URL, or where its source says, or why it can't be reached.
pub async fn current_url(sources: &Sources, definition: &Definition) -> Result<String, String> {
    match &definition.source {
        None => Ok(definition.mcp_url.clone()),
        Some(Jsonb(source)) => follow(sources, source).await,
    }
}

/// Points one of the owner's definitions at a credential, or at none.
pub async fn set_credential(
    db: impl sqlx::PgExecutor<'_>,
    owner: &str,
    id: Uuid,
    credential: Option<Uuid>,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update capability_definitions set credential_id = $3 where id = $1 and owner = $2",
    )
    .bind(id)
    .bind(owner)
    .bind(credential)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// Makes a definition; none if the owner has one by that name already.
pub async fn create(
    db: &PgPool,
    owner: &str,
    new: &NewDefinition,
) -> sqlx::Result<Option<Definition>> {
    insert(db, owner, Uuid::now_v7(), new, None).await
}

async fn insert(
    db: impl sqlx::PgExecutor<'_>,
    owner: &str,
    id: Uuid,
    new: &NewDefinition,
    source: Option<DefinitionSource>,
) -> sqlx::Result<Option<Definition>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into capability_definitions (id, owner, name, description, mcp_url, credential_id, source) \
         values ($1, $2, $3, $4, $5, $6, $7) on conflict (owner, name) do nothing returning {COLUMNS}"
    )))
    .bind(id)
    .bind(owner)
    .bind(&new.name)
    .bind(new.description.trim())
    .bind(&new.mcp_url)
    .bind(new.credential_id)
    .bind(source.map(Jsonb))
    .fetch_optional(db)
    .await
}

/// What became of adding an offered server.
#[derive(Debug)]
pub enum Added {
    Done(Definition),
    NotOffered,
    Taken,
    Invalid(String),
}

/// Adds a server a source offers as the owner's definition, following it (ADR 2, 2026-12-05). `credential` is the
/// chosen `token` credential's header (`Some(None)` for one sent as `Authorization`), if one was chosen: a server that
/// takes headers from Secrets needs one naming such a header, since the runtime doesn't read those Secrets.
pub async fn add_offered(
    db: &PgPool,
    sources: &Sources,
    owner: &str,
    add: &AddOfferedServer,
    credential: Option<Option<&str>>,
) -> sqlx::Result<Added> {
    if let Some(why) = invalid_naming(&add.name, &add.description) {
        return Ok(Added::Invalid(why));
    }
    let Some(offered) = sources.find(&add.reference).await else {
        return Ok(Added::NotOffered);
    };
    if !offered.headers.is_empty() {
        let fits = credential.flatten().is_some_and(|header| {
            offered
                .headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(header))
        });
        if !fits {
            return Ok(Added::Invalid(format!(
                "{} takes {}: give it a token credential whose header is one of them",
                offered.name,
                offered.headers.join(", ")
            )));
        }
    }
    let new = NewDefinition {
        name: add.name.clone(),
        description: add.description.clone(),
        mcp_url: offered.url,
        credential_id: add.credential_id,
    };
    let source = DefinitionSource {
        reference: offered.reference,
        kind: offered.kind,
        object: offered.object,
    };
    Ok(
        match insert(db, owner, Uuid::now_v7(), &new, Some(source)).await? {
            Some(definition) => Added::Done(definition),
            None => Added::Taken,
        },
    )
}

/// A server granted straight from the offer, as the owner's definition following it (ADR 2, 2026-12-05).
#[derive(Debug, Clone)]
pub struct Adoption {
    pub definition: Definition,
    /// It's to be added (with [`add_adopted`]) once the rest of the request is found good; else the owner has it.
    pub new: bool,
}

/// The owner's definition following an offered server, for granting it straight from the offer: the one they have,
/// or else one to add under `name`, described by its object, for a server that needs no credential. Nothing is
/// written, so a request refused for another reason leaves nothing behind. Refused as `add_offered` would say.
pub async fn adopt(
    db: &PgPool,
    sources: &Sources,
    owner: &str,
    name: &str,
    reference: &str,
) -> sqlx::Result<Result<Adoption, Added>> {
    if let Some(definition) = list(db, owner)
        .await?
        .into_iter()
        .find(|d| d.source.as_ref().is_some_and(|s| s.reference == reference))
    {
        return Ok(Ok(Adoption {
            definition,
            new: false,
        }));
    }
    let Some(offered) = sources.find(reference).await else {
        return Ok(Err(Added::NotOffered));
    };
    if !offered.headers.is_empty() {
        return Ok(Err(Added::Invalid(format!(
            "{} takes {}: add it in Settings with a token credential for it first",
            offered.name,
            offered.headers.join(", ")
        ))));
    }
    let description = format!(
        "The {} MCP server ({} {})",
        offered.name, offered.kind, offered.object
    );
    if let Some(why) = invalid_naming(name, &description) {
        return Ok(Err(Added::Invalid(why)));
    }
    if named(db, owner, name).await?.is_some() {
        return Ok(Err(Added::Taken));
    }
    Ok(Ok(Adoption {
        definition: Definition {
            id: Uuid::now_v7(),
            name: name.to_owned(),
            description,
            mcp_url: offered.url,
            credential_id: None,
            created_at: Utc::now(),
            source: Some(Jsonb(DefinitionSource {
                reference: offered.reference,
                kind: offered.kind,
                object: offered.object,
            })),
            available: None,
        },
        new: true,
    }))
}

/// Adds the new ones of `adoptions`, all or none: none if a name was taken meanwhile, saying which.
pub async fn add_adopted(
    db: &PgPool,
    owner: &str,
    adoptions: &[Adoption],
) -> sqlx::Result<Result<(), String>> {
    let mut tx = db.begin().await?;
    for Adoption { definition, .. } in adoptions.iter().filter(|a| a.new) {
        let new = NewDefinition {
            name: definition.name.clone(),
            description: definition.description.clone(),
            mcp_url: definition.mcp_url.clone(),
            credential_id: None,
        };
        let source = definition.source.as_ref().map(|s| s.0.clone());
        if insert(&mut *tx, owner, definition.id, &new, source)
            .await?
            .is_none()
        {
            return Ok(Err(format!(
                "you have a capability called {} already",
                definition.name
            )));
        }
    }
    tx.commit().await?;
    Ok(Ok(()))
}

/// What became of a change to a definition.
#[derive(Debug)]
pub enum Updated {
    Done(Definition),
    Missing,
    /// It follows a source, so its URL isn't the owner's to change.
    Sourced,
    Invalid(String),
}

/// Changes one of the owner's definitions. Checking a new URL's address and credential is the caller's.
pub async fn update(
    db: &PgPool,
    owner: &str,
    id: Uuid,
    update: &DefinitionUpdate,
) -> sqlx::Result<Updated> {
    if let Some(why) = update
        .description
        .as_deref()
        .and_then(invalid_description)
        .or_else(|| update.mcp_url.as_deref().and_then(invalid_url))
    {
        return Ok(Updated::Invalid(why));
    }
    // The source is checked in the same statement, so the refusal doesn't rest on an earlier read.
    let updated: Option<Definition> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update capability_definitions set description = coalesce($3, description), \
         mcp_url = coalesce($4, mcp_url), credential_id = case when $5 then $6 else credential_id end \
         where id = $1 and owner = $2 and ($4::text is null or source is null) returning {COLUMNS}"
    )))
    .bind(id)
    .bind(owner)
    .bind(update.description.as_deref().map(str::trim))
    .bind(update.mcp_url.as_deref())
    .bind(update.credential_id.is_some())
    .bind(update.credential_id.flatten())
    .fetch_optional(db)
    .await?;
    if let Some(definition) = updated {
        return Ok(Updated::Done(definition));
    }
    let sourced: Option<bool> = sqlx::query_scalar(
        "select source is not null from capability_definitions where id = $1 and owner = $2",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await?;
    Ok(match sourced {
        Some(true) => Updated::Sourced,
        _ => Updated::Missing,
    })
}

/// Holds one of the owner's definitions until the transaction ends, so a sign-in finishing and its deletion take turns;
/// it, if it's there.
pub async fn lock(
    tx: &mut sqlx::PgConnection,
    owner: &str,
    id: Uuid,
) -> sqlx::Result<Option<Definition>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from capability_definitions where id = $1 and owner = $2 for update"
    )))
    .bind(id)
    .bind(owner)
    .fetch_optional(tx)
    .await
}

/// Deletes one of the owner's definitions. Grants of it stay, and stop working: the server isn't served any more.
pub async fn delete(db: impl sqlx::PgExecutor<'_>, owner: &str, id: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("delete from capability_definitions where id = $1 and owner = $2")
            .bind(id)
            .bind(owner)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

/// A grant of a definition: its name as the capability, and what it is, for the grants list and the agent.
pub fn grant(definition: &Definition) -> Grant {
    Grant::new(
        &definition.name,
        json!({"definition": definition.id, "description": definition.description}),
    )
}

/// Whether a grant is of an MCP server the runtime serves: a definition's, or a built-in that's one.
pub fn serves(grant: &Grant) -> bool {
    grant.params.get("definition").is_some()
        || crate::capabilities::mcp_url(&grant.capability).is_some()
}

/// The MCP servers a session's grants give its agent, as (name, URL under `base`).
pub fn servers(grants: &[Grant], base: &str) -> Vec<(String, String)> {
    grants
        .iter()
        .filter(|grant| serves(grant))
        .map(|grant| {
            (
                grant.capability.clone(),
                format!("{base}{PREFIX}/{}", grant.capability),
            )
        })
        .collect()
}

/// The names of the MCP servers a session's grants give its agent, sorted, to tell one set from another.
pub fn server_names(grants: &[Grant]) -> Vec<String> {
    let mut names: Vec<String> = servers(grants, "")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names
}

/// `/servers/{name}` and below: a session's request to one of its MCP servers, forwarded if the session holds a
/// grant of it: a definition's with its credential, a built-in's with none.
pub async fn proxy(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(params): Path<Vec<(String, String)>>,
    request: Request,
) -> Response {
    let name = params
        .iter()
        .find(|(key, _)| key == "name")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    match forward(&state, &name, request).await {
        Ok(response) => response,
        Err(e) => {
            tracing::warn!(%peer, server = %name, error = %format!("{e:#}"), "proxying to an MCP server");
            unreachable(&name, &e)
        }
    }
}

/// What a session's MCP client gets when the server it asked for can't be reached (#480): the JSON-RPC error, with
/// the 502 that says the same to anything that isn't that client.
fn unreachable(name: &str, error: &anyhow::Error) -> Response {
    let message = format!("sloppod: the {name} server isn't reachable: {error:#}\n");
    (
        StatusCode::BAD_GATEWAY,
        Json(refusal(StatusCode::BAD_GATEWAY, message)),
    )
        .into_response()
}

fn refuse(status: StatusCode, message: String) -> anyhow::Result<Response> {
    Ok((status, Json(refusal(status, message))).into_response())
}

/// What a refusal looks like (#480): the request a session's MCP client made is a JSON-RPC call, so what it gets back
/// is a JSON-RPC error rather than plain text — with a null id, since the body isn't read before refusing (it may be
/// a stream being forwarded) — and the HTTP status says the same thing for anything that isn't that client. A server
/// the session doesn't hold is forbidden, one that can't be reached upstream and one that isn't available
/// unavailable, coded as every surface codes those kinds (`sloppod_base::api_error`).
fn refusal(status: StatusCode, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": ApiError::new(ErrorKind::of_status(status), message).rpc(),
    })
}

async fn forward(state: &AppState, name: &str, request: Request) -> anyhow::Result<Response> {
    let Some(session) = crate::identity::calling_session(state, request.headers()).await else {
        return refuse(
            StatusCode::FORBIDDEN,
            "sloppod: servers are only for session pods\n".into(),
        );
    };
    let session = db::get_session(&state.db, session)
        .await?
        .context("unknown session")?;
    if let Some(why) = session.not_acting() {
        return refuse(
            StatusCode::FORBIDDEN,
            format!("sloppod: this session is {why}, so it reaches no servers\n"),
        );
    }
    let grants = session.context().grants;
    let upstream = match upstream(&state.db, &state.sources, &session.owner, &grants, name).await? {
        Ok(upstream) => upstream,
        Err((status, message)) => return refuse(status, message),
    };

    let (parts, body) = request.into_parts();
    let below = parts
        .uri
        .path()
        .strip_prefix(&format!("{PREFIX}/{name}"))
        .unwrap_or("");
    let url = upstream_url(&upstream.mcp_url, below, parts.uri.query())?;
    let body = axum::body::to_bytes(body, MAX_BODY)
        .await
        .context("reading the request body")?;
    tracing::info!(session = %session.id, server = %name, method = %parts.method, "request to an MCP server");
    let identity = state.config.identity_headers();
    let request = Outgoing {
        reach: &state.reach,
        credentials: &state.credentials,
        identity: &identity,
        parts: &parts,
        url: &url,
        body: &body,
    };
    let Some(credential) = upstream.credential_id else {
        return request.send(Vec::new()).await;
    };
    let row = state
        .credentials
        .get(&session.owner, credential)
        .await?
        .context("the server's credential is gone")?;
    if row.kind == crate::credentials::OAUTH {
        return signed_in(request, name, &row, &upstream.mcp_url).await;
    }
    let secret = state.credentials.reveal(&row)?;
    request.send(vec![token_header(&row, secret)]).await
}

/// A session's request on its way to a server, which may be sent twice: again with a refreshed token after a `401`.
pub struct Outgoing<'a> {
    pub reach: &'a crate::proxy::Reach,
    pub credentials: &'a crate::credentials::Credentials,
    /// The deployment's headers that say who a request is from, never passed on.
    pub identity: &'a [String],
    pub parts: &'a axum::http::request::Parts,
    pub url: &'a str,
    pub body: &'a axum::body::Bytes,
}

impl Outgoing<'_> {
    /// Sends it with `set` attached. Whatever the agent sent as credentials isn't passed on: the definition's is the
    /// only one.
    async fn send(&self, set: Vec<(String, String)>) -> anyhow::Result<Response> {
        self.reach
            .forward(crate::proxy::Forward {
                method: self.parts.method.clone(),
                headers: &self.parts.headers,
                url: self.url,
                body: self.body.clone(),
                set,
                remove: vec!["authorization".into(), "cookie".into()],
                identity: self.identity,
            })
            .await
    }
}
/// What a session gets when the sign-in its server's definition uses has lapsed (ADR 21, 2026-12-08): unavailable, not
/// a `401`, which the agent's MCP client would take as its cue to sign in itself, from a pod that can't.
fn lapsed(name: &str, why: &str) -> anyhow::Result<Response> {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        format!(
            "sloppod: the {name} server's sign-in has lapsed ({why}); ask the owner to sign in to it again in Settings\n"
        ),
    )
}

/// Sends a request to a server the owner signed in to, with a fresh access token: refreshed first when it's about to
/// expire, and once more if the server answers `401` to it. The server's own challenges never reach the agent.
pub async fn signed_in(
    request: Outgoing<'_>,
    name: &str,
    credential: &crate::credentials::CredentialRow,
    server_url: &str,
) -> anyhow::Result<Response> {
    use crate::credentials::Access;
    let (reach, credentials) = (request.reach, request.credentials);
    let owner = &credential.owner;
    let mut refused: Option<Uuid> = None;
    // A token replaced while a request with it was out gets the request sent again, at most this often.
    let mut replaced = 0;
    loop {
        // A token goes only to the server it was issued for, which `access` checks on the row it takes it from: a
        // moved URL is another server.
        let token = match credentials
            .access(reach, owner, credential.id, server_url, refused)
            .await?
        {
            Access::Token(token) => token,
            Access::Lapsed(why) => return lapsed(name, &why),
            Access::Transient(why) => return Ok(unreachable(name, &anyhow::anyhow!(why))),
            Access::Gone => anyhow::bail!("the server's credential is gone"),
        };
        let mut response = request
            .send(vec![(
                "authorization".into(),
                format!("Bearer {}", token.token),
            )])
            .await?;
        match response.status() {
            StatusCode::UNAUTHORIZED if refused.is_none() => {
                refused = Some(token.generation);
                continue;
            }
            StatusCode::UNAUTHORIZED => {
                let why = "the server refused a token just refreshed";
                match credentials
                    .sign_out_refused(credential.id, token.generation, why)
                    .await?
                {
                    crate::credentials::Refusal::Lapsed => {}
                    // Another request refreshed it, or the owner signed in again, while this one was out.
                    crate::credentials::Refusal::Replaced if replaced < 2 => {
                        replaced += 1;
                        refused = None;
                        continue;
                    }
                    // Nothing refused the tokens it has now, so its sign-in stands.
                    crate::credentials::Refusal::Replaced => {
                        let why = "its sign-in kept changing while the request was out";
                        return Ok(unreachable(name, &anyhow::anyhow!(why)));
                    }
                }
                tracing::info!(%owner, credential = %credential.id, server = %name, "an OAuth sign-in lapsed: {why}");
                return lapsed(name, why);
            }
            StatusCode::FORBIDDEN => {
                if let Some(scopes) = crate::credentials::insufficient_scope(response.headers()) {
                    credentials.challenge(credential.id, &scopes).await?;
                    let scopes = if scopes.is_empty() {
                        "it didn't say which".to_owned()
                    } else {
                        scopes.join(" ")
                    };
                    return refuse(
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!(
                            "sloppod: the {name} server needs scopes its sign-in didn't give ({scopes}); ask the owner to \
                             sign in to it again in Settings, which will offer them\n"
                        ),
                    );
                }
            }
            _ => {}
        }
        response
            .headers_mut()
            .remove(axum::http::header::WWW_AUTHENTICATE);
        return Ok(response);
    }
}

/// The server a session's request for `name` goes to.
#[derive(Debug, PartialEq, Eq)]
pub struct Upstream {
    pub mcp_url: String,
    pub credential_id: Option<Uuid>,
}

/// Which server a session with `grants` reaches as `name`, or why it reaches none, as a status and a message for the
/// agent: a built-in that's an MCP server from its URL with no credential, or the owner's definition of that name if
/// it's the one granted, at its source's current URL if it follows one. The address checks (#349) are the forwarding's,
/// on whichever URL this gives.
pub async fn upstream(
    db: &PgPool,
    sources: &Sources,
    owner: &str,
    grants: &[Grant],
    name: &str,
) -> sqlx::Result<Result<Upstream, (StatusCode, String)>> {
    let Some(grant) = grants
        .iter()
        .find(|grant| grant.capability == name && serves(grant))
    else {
        return Ok(Err((
            StatusCode::FORBIDDEN,
            format!(
                "sloppod: this session has no grant of {name}; the user can grant it in the session's grants\n"
            ),
        )));
    };
    if let Some(url) = crate::capabilities::mcp_url(name) {
        return Ok(Ok(Upstream {
            mcp_url: url.to_owned(),
            credential_id: None,
        }));
    }
    let Some(definition) = named(db, owner, name).await? else {
        return Ok(Err((
            StatusCode::NOT_FOUND,
            format!("sloppod: the {name} capability was deleted; tell the user\n"),
        )));
    };
    // A definition deleted and made again under its name isn't the one granted.
    if grant.params["definition"] != json!(definition.id) {
        return Ok(Err((
            StatusCode::FORBIDDEN,
            format!(
                "sloppod: {name} was redefined since it was granted; the user can grant it again\n"
            ),
        )));
    }
    let mcp_url = match &definition.source {
        None => definition.mcp_url,
        Some(Jsonb(source)) => match follow(sources, source).await {
            Ok(url) => url,
            Err(why) => {
                return Ok(Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("sloppod: the {name} server {why}; tell the user\n"),
                )));
            }
        },
    };
    Ok(Ok(Upstream {
        mcp_url,
        credential_id: definition.credential_id,
    }))
}

/// Where a sourced definition's server is now, or why it can't be reached there.
async fn follow(sources: &Sources, source: &DefinitionSource) -> Result<String, String> {
    reachable_at(source, sources.resolve(&source.reference).await)
}

/// Whether a source's word on a sourced definition's object lets it be served, and where: shared by the proxy and
/// the API, so they agree.
fn reachable_at(source: &DefinitionSource, state: Option<ServerState>) -> Result<String, String> {
    let object = format!("{} {}", source.kind, source.object);
    let Some(state) = state else {
        return Err(format!("is unavailable: its {object} is gone"));
    };
    if !state.available || state.url.is_empty() {
        return Err(format!("is unavailable: its {object} isn't ready"));
    }
    if let Some(why) = invalid_url(&state.url) {
        return Err(format!(
            "is unavailable: its {object} gives a URL that won't do ({why})"
        ));
    }
    Ok(state.url)
}

/// The owner's definitions as the API shows them: a sourced one at its object's current URL, and whether it's
/// available there.
pub async fn shown(sources: &Sources, mut definitions: Vec<Definition>) -> Vec<Definition> {
    for definition in &mut definitions {
        let Some(Jsonb(source)) = &definition.source else {
            continue;
        };
        let state = sources.resolve(&source.reference).await;
        if let Some(state) = &state
            && !state.url.is_empty()
        {
            definition.mcp_url = state.url.clone();
        }
        definition.available = Some(reachable_at(source, state).is_ok());
    }
    definitions
}

/// Where a request goes: the server's own URL for the bare path, and paths below it for the rest (a separate SSE
/// endpoint, say). Path and query are kept apart: the request's query follows the URL's own, if it has one.
fn upstream_url(mcp_url: &str, below: &str, query: Option<&str>) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(mcp_url)?;
    let below = match below {
        "" | "/" => String::new(),
        below => crate::proxy::canonical_path(below)
            .map_err(|e| anyhow::anyhow!("an invalid path: {e}"))?,
    };
    if !below.is_empty() {
        let path = format!("{}{below}", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        let joined = match url.query() {
            Some(own) if !own.is_empty() => format!("{own}&{query}"),
            _ => query.to_owned(),
        };
        url.set_query(Some(&joined));
    }
    Ok(url.into())
}

/// The header a `token` credential is sent as: `Authorization: Bearer <token>`, or its own header if it names one.
fn token_header(row: &crate::credentials::CredentialRow, secret: String) -> (String, String) {
    match row.config("header") {
        Some(header) => (header.to_owned(), secret),
        None => ("authorization".to_owned(), format!("Bearer {secret}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server a session asked for couldn't be reached: the same JSON-RPC error a refusal is, and the 502 that
    /// says so to anything else (#480). This is the response the proxy's error path builds, not just the helper.
    #[tokio::test]
    async fn a_server_that_cant_be_reached_is_a_json_rpc_error() {
        let response = unreachable("logs", &anyhow::anyhow!("connection refused"));
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["jsonrpc"], "2.0");
        assert!(body["id"].is_null(), "{body}");
        assert_eq!(body["error"]["code"].as_i64(), Some(-32005));
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("the logs server isn't reachable"),
            "{body}"
        );
    }

    /// What a session's MCP client gets when sloppod refuses it: a JSON-RPC error, since the request it made is a
    /// JSON-RPC call, rather than the plain text anything else gets (#480).
    #[test]
    fn a_refusal_is_a_json_rpc_error() {
        let refused = refusal(
            StatusCode::FORBIDDEN,
            "sloppod: this session is parked, so it reaches no servers\n".into(),
        );
        assert_eq!(refused["jsonrpc"], "2.0");
        assert!(refused["id"].is_null(), "{refused}");
        assert_eq!(refused["error"]["code"].as_i64(), Some(-32003));
        assert_eq!(refused["error"]["data"]["code"], "forbidden");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("this session is parked"),
            "{refused}"
        );
        // A server that can't be reached is an upstream failure, not something the request got wrong.
        assert_eq!(
            refusal(
                StatusCode::BAD_GATEWAY,
                "sloppod: the logs server isn't reachable\n".into()
            )["error"]["code"]
                .as_i64(),
            Some(-32005)
        );
        // One whose source says it isn't available is unavailable.
        assert_eq!(
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "sloppod: the fetch server is unavailable\n".into()
            )["error"]["code"]
                .as_i64(),
            Some(-32006)
        );
    }

    fn new(name: &str, url: &str) -> NewDefinition {
        NewDefinition {
            name: name.into(),
            description: "Production logs".into(),
            mcp_url: url.into(),
            credential_id: None,
        }
    }

    #[test]
    fn an_object_s_name_is_suggested_as_a_definition_s_unless_sloppod_keeps_it() {
        assert_eq!(
            suggested_name("victoriametrics").as_deref(),
            Some("victoriametrics")
        );
        assert_eq!(
            suggested_name("2 Fetch_Tool!").as_deref(),
            Some("fetch-tool")
        );
        assert_eq!(suggested_name(&"a".repeat(40)).map(|n| n.len()), Some(32));
        for kept in ["github", "work", "docs", "sloppod", "memini", "123"] {
            assert_eq!(suggested_name(kept), None, "{kept}");
        }
    }

    #[test]
    fn a_definition_needs_a_free_name_and_a_server() {
        assert_eq!(
            invalid(&new(
                "victorialogs",
                "http://vl-mcp.monitoring.svc:8080/mcp"
            )),
            None
        );
        for (name, url) in [
            ("docs", "https://x/mcp"),
            ("sloppod", "https://x/mcp"),
            ("Logs", "https://x/mcp"),
            ("logs!", "https://x/mcp"),
            ("9logs", "https://x/mcp"),
            ("logs", "ftp://x/mcp"),
            ("logs", "not a url"),
            ("logs", "https://user:pass@x/mcp"),
        ] {
            assert!(invalid(&new(name, url)).is_some(), "{name} {url}");
        }
        let mut blank = new("logs", "https://x/mcp");
        blank.description = " ".into();
        assert!(invalid(&blank).is_some());
    }

    #[test]
    fn requests_go_to_the_server_s_url_with_their_path_and_query_kept_apart() {
        let to =
            |url: &str, below: &str, query: Option<&str>| upstream_url(url, below, query).unwrap();
        assert_eq!(to("https://x/mcp", "", None), "https://x/mcp");
        assert_eq!(to("https://x/mcp", "/", None), "https://x/mcp");
        assert_eq!(
            to("https://x/mcp", "", Some("cursor=1")),
            "https://x/mcp?cursor=1"
        );
        assert_eq!(
            to("https://x/mcp", "/messages", None),
            "https://x/mcp/messages"
        );
        assert_eq!(
            to("https://x/mcp/", "/messages", Some("a=b")),
            "https://x/mcp/messages?a=b"
        );
        assert_eq!(
            to("https://x/mcp?tenant=a", "/messages", None),
            "https://x/mcp/messages?tenant=a"
        );
        assert_eq!(
            to("https://x/mcp?tenant=a", "", Some("cursor=1")),
            "https://x/mcp?tenant=a&cursor=1"
        );
        assert_eq!(
            to("http://vl.svc:8080/mcp", "/%6Dsg", None),
            "http://vl.svc:8080/mcp/msg"
        );
        assert!(upstream_url("https://x/mcp", "/../admin", None).is_err());
    }

    #[test]
    fn grants_of_definitions_become_the_agent_s_servers() {
        let definition = Definition {
            id: Uuid::nil(),
            name: "victorialogs".into(),
            description: "Production logs".into(),
            mcp_url: "http://vl:8080/mcp".into(),
            credential_id: None,
            created_at: Utc::now(),
            source: None,
            available: None,
        };
        let grants = vec![
            Grant::new(sloppod_contracts::capability::DOCS, json!({})),
            Grant::new(sloppod_contracts::capability::GITHUB, json!({})),
            grant(&definition),
        ];
        assert_eq!(
            servers(&grants, "http://127.0.0.1:7777"),
            [
                (
                    "docs".to_owned(),
                    "http://127.0.0.1:7777/servers/docs".to_owned()
                ),
                (
                    "victorialogs".to_owned(),
                    "http://127.0.0.1:7777/servers/victorialogs".to_owned()
                )
            ]
        );
        assert_eq!(crate::grants::describe(&grants[2]), "Production logs");
    }

    /// Whatever credential a session's request to an MCP server carries, the server never sees it: not the pod's token,
    /// and not a Kubernetes API token for the session's ServiceAccount (ADR 11, 2026-12-10), which only the kube
    /// listener attaches on its way to the API server and which never enters the pod.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_session_s_credentials_never_reach_an_mcp_server(db: sqlx::PgPool) {
        use base64::Engine;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let kept = seen.clone();
        let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
            kept.lock()
                .unwrap()
                .extend(headers.keys().map(|n| n.to_string()));
            async { "ok" }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials = crate::credentials::Credentials::new(
            db,
            sloppod_base::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap();
        let (parts, _) = axum::http::Request::builder()
            .method("POST")
            .uri("/servers/logs/mcp")
            .header(
                "authorization",
                "Bearer eyJhbGciOiJSUzI1NiJ9.kube-api-token",
            )
            .header("cookie", "a=b")
            .header("x-kept", "1")
            .body(())
            .unwrap()
            .into_parts();
        let reach = crate::proxy::Reach::local(std::time::Duration::from_secs(5));
        let body = axum::body::Bytes::new();
        let response = Outgoing {
            reach: &reach,
            credentials: &credentials,
            identity: &[],
            parts: &parts,
            url: &url,
            body: &body,
        }
        .send(Vec::new())
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&"x-kept".to_owned()), "{seen:?}");
        assert!(
            !seen.iter().any(|h| h == "authorization" || h == "cookie"),
            "{seen:?}"
        );
    }
}
