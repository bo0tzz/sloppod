//! The runtime as the OAuth client of MCP servers that only take OAuth (ADR 21, 2026-12-08; MCP's authorization spec
//! as of 2026-07-28 and the Client ID Metadata Document draft). The owner signs in to a definition's server from
//! Settings; what that gets is kept as an `oauth` credential (`sloppod_accounts::credentials`, which also refreshes it),
//! and the proxy (`definitions`) attaches its access token to sessions' requests, so no token enters a pod.
//!
//! Here: the client ID metadata document, discovery (the protected resource's metadata, then its authorization
//! server's), choosing a client (pre-registered, CIMD, DCR, in the spec's order), starting a sign-in (PKCE, `state`,
//! `resource`) and its callback.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sloppod_base::proxy::{Reach, bounded};
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::credentials::{
    CredentialRow, Flow, OAUTH_MAX_ANSWER, Registration, TokenAuth, TokenError, challenged,
    oauth_flow, token_request,
};
use crate::definitions::Definition;
use crate::users::User;

/// Where the client ID metadata document is served, under the public URL: the client's ID at every authorization
/// server, so it never changes.
pub const CLIENT_PATH: &str = "/oauth/client";
/// Where a sign-in comes back to, under the public URL.
pub const CALLBACK_PATH: &str = "/oauth/callback";

/// How long a sign-in that was started can come back.
const PENDING_FOR: Duration = Duration::minutes(10);

/// Why signing in is off, for a `409` and Settings.
const NO_PUBLIC_URL: &str =
    "signing in to servers needs sloppod's public URL (publicUrl in the chart), which isn't set";

/// The client ID: the document's URL.
pub fn client_id(public_url: &str) -> String {
    format!("{public_url}{CLIENT_PATH}")
}

/// Where the owner's browser comes back to.
pub fn redirect_uri(public_url: &str) -> String {
    format!("{public_url}{CALLBACK_PATH}")
}

/// The client ID metadata document: the same for every authorization server and owner, built from settings only.
pub fn document(public_url: &str, client_name: &str) -> Value {
    json!({
        "client_id": client_id(public_url),
        "client_name": client_name,
        "client_uri": public_url,
        "redirect_uris": [redirect_uri(public_url)],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_methods_supported": ["none"],
        "token_endpoint_auth_method": "none",
    })
}

/// `GET /oauth/client`, which authorization servers fetch without signing in: the document, and nothing else.
pub async fn client_document(State(state): State<AppState>) -> Response {
    let Some(public_url) = state.config.public_url.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [(header::CACHE_CONTROL, "max-age=3600")],
        Json(document(public_url, &state.config.oauth_client_name)),
    )
        .into_response()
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

/// The parameters of a `WWW-Authenticate` header's challenges (RFC 9110 §11.6.1), lowercased names, as far as the
/// sign-in needs them: `resource_metadata`, `scope` and `error`. Quoted values are unescaped.
pub fn challenge_params(header: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut rest = header;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        let Some(eq) = rest.find('=') else { break };
        let name_part = &rest[..eq];
        // A scheme comes before the first parameter of its challenge: `Bearer realm="x"`.
        let name = name_part
            .rsplit(|c: char| c.is_whitespace() || c == ',')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        rest = rest[eq + 1..].trim_start();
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
        if !name.is_empty() {
            params.push((name, value));
        }
    }
    params
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

fn split_scopes(scope: &str) -> Vec<String> {
    scope.split_whitespace().map(str::to_owned).collect()
}

/// The `scope` a `403`'s `insufficient_scope` challenge asks for, if that's what it is.
pub fn insufficient_scope(headers: &HeaderMap) -> Option<Vec<String>> {
    let header = headers.get(header::WWW_AUTHENTICATE)?.to_str().ok()?;
    let params = challenge_params(header);
    (param(&params, "error") == Some("insufficient_scope")).then(|| {
        param(&params, "scope")
            .map(split_scopes)
            .unwrap_or_default()
    })
}

/// The RFC 9728 well-known URIs of a resource's metadata, in the spec's order: with the server's path, then at the root.
fn resource_metadata_uris(resource: &url::Url) -> Vec<String> {
    let origin = resource.origin().ascii_serialization();
    let path = resource.path().trim_end_matches('/');
    let mut uris = Vec::new();
    if !path.is_empty() {
        uris.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    uris.push(format!("{origin}/.well-known/oauth-protected-resource"));
    uris
}

/// Where an authorization server's metadata may be, in the spec's order: for an issuer with a path, RFC 8414 with it
/// inserted, OpenID Connect Discovery with it inserted, then with it appended; without one, RFC 8414, then OIDC.
fn authorization_metadata_uris(issuer: &url::Url) -> Vec<String> {
    let origin = issuer.origin().ascii_serialization();
    let path = issuer.path().trim_end_matches('/');
    if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
        ]
    }
}

/// Whether one of an authorization server's endpoints will do: `https`, as the spec requires, unless the deployment
/// is an end-to-end test's (`SLOPPOD_OAUTH_INSECURE_HTTP`).
fn secure_enough(url: &str, insecure: bool) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.host_str().is_some()
            && (u.scheme() == "https" || (insecure && u.scheme() == "http"))
            && u.username().is_empty()
    })
}

/// A JSON document at `url`, read as the sign-in reads everything a server points it at: through `reach`, without
/// redirects, within 10 seconds and 64 KiB. `None` for an answer that isn't a `200` with a JSON object.
async fn get_json(reach: &Reach, url: &str) -> Result<Option<Value>, String> {
    let response = reach
        .own_request(Method::GET, url)
        .map_err(|e| format!("{e:#}"))?
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| format!("{url} can't be reached: {e}"))?;
    if response.status() != StatusCode::OK {
        return Ok(None);
    }
    let body = bounded(response, OAUTH_MAX_ANSWER)
        .await
        .map_err(|e| format!("reading {url}: {e:#}"))?;
    Ok(serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object))
}

/// What discovery found: the resource the server says it is, the authorization server to sign in at and its metadata,
/// and the scopes the server named.
#[derive(Debug, Clone)]
pub struct Found {
    pub resource: String,
    pub issuer: String,
    pub metadata: Value,
    /// The `scope` of the server's `401` challenge.
    pub challenged: Option<Vec<String>>,
    /// The protected resource metadata's `scopes_supported`.
    pub resource_scopes: Option<Vec<String>>,
}

fn strings(value: &Value) -> Option<Vec<String>> {
    Some(
        value
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

/// Discovers how to sign in to the MCP server at `url` (ADR 21's steps 1 to 5). `previous_issuer` is the one an
/// earlier sign-in used, taken again if the server still lists it, which keeps its client.
pub async fn discover(
    reach: &Reach,
    insecure: bool,
    url: &str,
    previous_issuer: Option<&str>,
) -> Result<Found, String> {
    let parsed =
        url::Url::parse(url).map_err(|e| format!("the server's URL doesn't parse: {e}"))?;
    // 1. An unauthenticated request, for the challenge.
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "sloppod", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let response = reach
        .own_request(Method::POST, url)
        .map_err(|e| format!("{e:#}"))?
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(initialize.to_string())
        .send()
        .await
        .map_err(|e| format!("the server can't be reached: {e}"))?;
    let params = if response.status() == StatusCode::UNAUTHORIZED {
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(challenge_params)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let challenged = param(&params, "scope").map(split_scopes);
    let metadata = match param(&params, "resource_metadata") {
        Some(at) => {
            if canonical(at).is_none() {
                return Err(format!(
                    "the server's challenge names resource metadata at {at}, which isn't an http(s) URL"
                ));
            }
            get_json(reach, at)
                .await?
                .ok_or_else(|| format!("the server's resource metadata at {at} can't be read"))?
        }
        None => {
            let mut found = None;
            let uris = resource_metadata_uris(&parsed);
            for uri in &uris {
                if let Some(metadata) = get_json(reach, uri).await? {
                    found = Some(metadata);
                    break;
                }
            }
            found.ok_or_else(|| {
                format!(
                    "the server says nothing of how to sign in to it: its answer has no resource_metadata and there's \
                     no protected resource metadata at {}",
                    uris.join(" or ")
                )
            })?
        }
    };
    // 2. It must describe this server.
    let resource = metadata["resource"]
        .as_str()
        .ok_or("the server's resource metadata names no resource")?
        .to_owned();
    if !same_resource(&resource, url) {
        return Err(format!(
            "the server's resource metadata is for {resource}, not {url}: it describes another server"
        ));
    }
    // 3. Which authorization server.
    let servers = strings(&metadata["authorization_servers"]).unwrap_or_default();
    let issuer = previous_issuer
        .filter(|previous| servers.iter().any(|s| s == previous))
        .map(str::to_owned)
        .or_else(|| servers.first().cloned())
        .ok_or("the server's resource metadata names no authorization server")?;
    if !secure_enough(&issuer, insecure) {
        return Err(format!(
            "its authorization server {issuer} isn't https, which the spec requires"
        ));
    }
    // 4. The authorization server's metadata, whose issuer must be the one asked for.
    let issuer_url =
        url::Url::parse(&issuer).map_err(|e| format!("{issuer} doesn't parse: {e}"))?;
    let mut authorization = None;
    for uri in authorization_metadata_uris(&issuer_url) {
        if let Some(document) = get_json(reach, &uri).await?
            && document["issuer"].as_str() == Some(issuer.as_str())
        {
            authorization = Some(document);
            break;
        }
    }
    let authorization =
        authorization.ok_or_else(|| format!("{issuer} publishes no metadata of its own"))?;
    // 5. PKCE with S256, and endpoints that will do.
    let methods = strings(&authorization["code_challenge_methods_supported"]).unwrap_or_default();
    if !methods.iter().any(|m| m == "S256") {
        return Err(format!(
            "{issuer} doesn't say it supports PKCE with S256, which the spec requires"
        ));
    }
    for endpoint in ["authorization_endpoint", "token_endpoint"] {
        match authorization[endpoint].as_str() {
            Some(at) if secure_enough(at, insecure) => {}
            Some(at) => return Err(format!("{issuer}'s {endpoint} {at} isn't https")),
            None => return Err(format!("{issuer}'s metadata has no {endpoint}")),
        }
    }
    Ok(Found {
        resource,
        issuer,
        metadata: authorization,
        challenged,
        resource_scopes: strings(&metadata["scopes_supported"]),
    })
}

impl Found {
    fn endpoint(&self, name: &str, insecure: bool) -> Option<String> {
        self.metadata[name]
            .as_str()
            .filter(|at| secure_enough(at, insecure))
            .map(str::to_owned)
    }

    fn supports_cimd(&self) -> bool {
        self.metadata["client_id_metadata_document_supported"] == json!(true)
    }

    fn issues_iss(&self) -> bool {
        self.metadata["authorization_response_iss_parameter_supported"] == json!(true)
    }

    /// How a confidential client sends its secret: as the authorization server lists it, `client_secret_basic` when
    /// it doesn't say (RFC 8414's default).
    fn secret_auth(&self) -> TokenAuth {
        let methods = strings(&self.metadata["token_endpoint_auth_methods_supported"]);
        match methods {
            Some(methods) if !methods.iter().any(|m| m == "client_secret_basic") => {
                if methods.iter().any(|m| m == "client_secret_post") {
                    TokenAuth::ClientSecretPost
                } else {
                    TokenAuth::ClientSecretBasic
                }
            }
            _ => TokenAuth::ClientSecretBasic,
        }
    }

    /// The scopes to ask for by default: the challenge's, else the resource metadata's, else none, plus
    /// `offline_access` when the authorization server offers it. A sign-in again to the same authorization server
    /// starts from what it asked for last, plus what servers asked for since.
    pub fn scopes(&self, previous: Option<&CredentialRow>) -> Vec<String> {
        let mut scopes = match previous.and_then(|row| Some((row, oauth_flow(row)?))) {
            Some((row, flow)) if flow.issuer == self.issuer => {
                let mut scopes = flow.scopes;
                scopes.extend(challenged(row));
                scopes
            }
            _ => self
                .challenged
                .clone()
                .or_else(|| self.resource_scopes.clone())
                .unwrap_or_default(),
        };
        let offered = strings(&self.metadata["scopes_supported"]).unwrap_or_default();
        if offered.iter().any(|s| s == "offline_access") {
            scopes.push("offline_access".into());
        }
        let mut seen = std::collections::HashSet::new();
        scopes.retain(|s| !s.is_empty() && seen.insert(s.clone()));
        scopes
    }
}

/// A client the owner gives on the sign-in form, registered by hand with the authorization server.
#[derive(Debug, Clone, Deserialize)]
pub struct GivenClient {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
}

/// The client a sign-in would use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// One the owner gave, now or for this issuer before: its ID, how it authenticates and its secret.
    PreRegistered(String, TokenAuth, Option<String>),
    /// The client ID metadata document.
    Cimd,
    /// One registered dynamically before, with this issuer.
    Registered(String, TokenAuth, Option<String>),
    /// To be registered dynamically, at this endpoint.
    Register(String),
    /// None works, and why.
    None(String),
}

impl Choice {
    fn registration(&self) -> &'static str {
        match self {
            Choice::PreRegistered(..) => "pre-registered",
            Choice::Cimd => "cimd",
            Choice::Registered(..) | Choice::Register(_) => "dcr",
            Choice::None(_) => "none",
        }
    }
}

/// Which client to sign in as, in the spec's order: one the owner gives (or gave before, for this issuer), the
/// client ID metadata document when the authorization server says it takes one, then dynamic registration (a client
/// registered before with this issuer, else a new one). `previous` is the definition's credential, with its client
/// secret.
pub fn choose(
    found: &Found,
    insecure: bool,
    given: Option<&GivenClient>,
    previous: Option<(&Flow, Option<String>)>,
) -> Choice {
    if let Some(given) = given.filter(|g| !g.client_id.trim().is_empty()) {
        let secret = given
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let auth = if secret.is_some() {
            found.secret_auth()
        } else {
            TokenAuth::None
        };
        return Choice::PreRegistered(given.client_id.trim().to_owned(), auth, secret);
    }
    let mut why = Vec::new();
    if let Some((flow, secret)) = &previous
        && flow.registration == Registration::PreRegistered
    {
        if flow.issuer == found.issuer {
            return Choice::PreRegistered(flow.client_id.clone(), flow.token_auth, secret.clone());
        }
        why.push(format!(
            "the client you gave was for {}, and a client belongs to the server that issued it",
            flow.issuer
        ));
    }
    if found.supports_cimd() {
        return Choice::Cimd;
    }
    if let Some((flow, secret)) = &previous
        && flow.registration == Registration::Dcr
        && flow.issuer == found.issuer
    {
        return Choice::Registered(flow.client_id.clone(), flow.token_auth, secret.clone());
    }
    if let Some(endpoint) = found.endpoint("registration_endpoint", insecure) {
        return Choice::Register(endpoint);
    }
    why.push(format!(
        "{} takes neither a client ID metadata document nor dynamic registration",
        found.issuer
    ));
    Choice::None(why.join("; "))
}

/// Registers the runtime's document with an authorization server (RFC 7591), as the spec asks: a web application.
async fn register(
    reach: &Reach,
    endpoint: &str,
    public_url: &str,
    client_name: &str,
) -> Result<(String, TokenAuth, Option<String>), String> {
    let mut metadata = document(public_url, client_name);
    let object = metadata.as_object_mut().expect("the document is an object");
    object.remove("client_id");
    object.remove("token_endpoint_auth_methods_supported");
    object.insert("application_type".into(), json!("web"));
    let response = reach
        .own_request(Method::POST, endpoint)
        .map_err(|e| format!("{e:#}"))?
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(metadata.to_string())
        .send()
        .await
        .map_err(|e| format!("its registration endpoint can't be reached: {e}"))?;
    let status = response.status();
    let body = bounded(response, OAUTH_MAX_ANSWER)
        .await
        .map_err(|e| format!("reading its registration's answer: {e:#}"))?;
    let answer: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !status.is_success() {
        let error = answer["error_description"]
            .as_str()
            .or(answer["error"].as_str())
            .map_or_else(|| status.to_string(), str::to_owned);
        return Err(format!("it refused to register sloppod: {error}"));
    }
    let client_id = answer["client_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("its registration gave no client_id")?
        .to_owned();
    let secret = answer["client_secret"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auth = match (answer["token_endpoint_auth_method"].as_str(), &secret) {
        (_, None) | (Some("none"), _) => TokenAuth::None,
        (Some("client_secret_post"), Some(_)) => TokenAuth::ClientSecretPost,
        _ => TokenAuth::ClientSecretBasic,
    };
    Ok((client_id, auth, secret))
}

/// One of the owner's definitions, at its server's URL now: its own, or its source's.
async fn definition(
    state: &AppState,
    owner: &str,
    id: Uuid,
) -> ApiResult<(Definition, Result<String, String>)> {
    let definition = crate::definitions::get(&state.db, owner, id)
        .await?
        .ok_or_else(not_found)?;
    let url = crate::definitions::current_url(&state.sources, &definition).await;
    Ok((definition, url))
}

/// What the sign-in form shows before the owner signs in (`OAuthDiscovery` in docs/api.md).
#[derive(Debug, Default, Serialize)]
pub struct Discovery {
    #[serde(skip_serializing_if = "Option::is_none")]
    resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    registration: &'static str,
    scopes: Vec<String>,
    redirect_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    signed_in: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<String>,
}

/// `GET /api/v1/capabilities/{id}/oauth`: discovers now how the owner would sign in to the definition's server.
pub async fn get_discovery(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Discovery>> {
    let public_url = state
        .config
        .public_url
        .clone()
        .ok_or_else(|| ApiError::conflict(NO_PUBLIC_URL))?;
    let (_, url) = definition(&state, &user, id).await?;
    let previous = state.credentials.oauth_of(&user, id).await?;
    let mut shown = Discovery {
        registration: "none",
        redirect_uri: redirect_uri(&public_url),
        signed_in: previous.as_ref().map(|row| row.id),
        ..Default::default()
    };
    let url = match url {
        Ok(url) => url,
        Err(why) => {
            shown.why = Some(format!("the server {why}"));
            return Ok(Json(shown));
        }
    };
    let previous_flow = previous.as_ref().and_then(oauth_flow);
    let insecure = state.config.oauth_insecure_http;
    let found = match discover(
        &state.reach,
        insecure,
        &url,
        previous_flow.as_ref().map(|f| f.issuer.as_str()),
    )
    .await
    {
        Ok(found) => found,
        Err(why) => {
            shown.why = Some(why);
            return Ok(Json(shown));
        }
    };
    let secret = match &previous {
        Some(row) => state.credentials.oauth_client_secret(row)?,
        None => None,
    };
    let choice = choose(
        &found,
        insecure,
        None,
        previous_flow.as_ref().map(|f| (f, secret)),
    );
    shown.registration = choice.registration();
    if let Choice::None(why) = &choice {
        shown.why = Some(format!(
            "{why}. Register a client with it, with the redirect URI {}, and give its ID (and secret) here",
            shown.redirect_uri
        ));
    }
    shown.scopes = found.scopes(previous.as_ref());
    shown.resource = Some(found.resource);
    shown.issuer = Some(found.issuer);
    Ok(Json(shown))
}

#[derive(Debug, Deserialize)]
pub struct StartSignIn {
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    client: Option<GivenClient>,
}

/// A sign-in started and not yet come back, as it's kept until then.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    #[serde(flatten)]
    flow: Flow,
    /// The authorization server says it sends `iss` back, so an answer without one is refused (RFC 9207).
    #[serde(default)]
    iss_required: bool,
}

fn random_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn state_hash(state: &str) -> String {
    Sha256::digest(state.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `POST /api/v1/capabilities/{id}/oauth`: starts a sign-in to the definition's server, giving the URL the browser goes
/// to. Discovery runs again, so it's what's true now; a client registered dynamically is registered here.
pub async fn start(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    Json(body): Json<StartSignIn>,
) -> ApiResult<Json<Value>> {
    let public_url = state
        .config
        .public_url
        .clone()
        .ok_or_else(|| ApiError::conflict(NO_PUBLIC_URL))?;
    let (definition, url) = definition(&state, &user, id).await?;
    let url = url.map_err(|why| bad_request(format!("the server {why}")))?;
    let previous = state.credentials.oauth_of(&user, id).await?;
    let previous_flow = previous.as_ref().and_then(oauth_flow);
    let insecure = state.config.oauth_insecure_http;
    let found = discover(
        &state.reach,
        insecure,
        &url,
        previous_flow.as_ref().map(|f| f.issuer.as_str()),
    )
    .await
    .map_err(bad_request)?;
    let secret = match &previous {
        Some(row) => state.credentials.oauth_client_secret(row)?,
        None => None,
    };
    let redirect = redirect_uri(&public_url);
    let (client_id, registration, token_auth, client_secret) = match choose(
        &found,
        insecure,
        body.client.as_ref(),
        previous_flow.as_ref().map(|f| (f, secret)),
    ) {
        Choice::PreRegistered(id, auth, secret) => (id, Registration::PreRegistered, auth, secret),
        Choice::Cimd => (
            client_id(&public_url),
            Registration::Cimd,
            TokenAuth::None,
            None,
        ),
        Choice::Registered(id, auth, secret) => (id, Registration::Dcr, auth, secret),
        Choice::Register(endpoint) => {
            let (id, auth, secret) = register(
                &state.reach,
                &endpoint,
                &public_url,
                &state.config.oauth_client_name,
            )
            .await
            .map_err(|why| {
                bad_request(format!(
                    "{}: {why}. Register a client with it, with the redirect URI {redirect}, and give its ID (and secret) here",
                    found.issuer
                ))
            })?;
            (id, Registration::Dcr, auth, secret)
        }
        Choice::None(why) => {
            return Err(bad_request(format!(
                "{why}. Register a client with it, with the redirect URI {redirect}, and give its ID (and secret) here"
            )));
        }
    };
    let scopes: Vec<String> = match body.scopes {
        Some(scopes) => scopes
            .iter()
            .flat_map(|s| s.split_whitespace())
            .map(str::to_owned)
            .collect(),
        None => found.scopes(previous.as_ref()),
    };
    let flow = Flow {
        definition: definition.id,
        resource: found.resource.clone(),
        issuer: found.issuer.clone(),
        authorization_endpoint: found
            .endpoint("authorization_endpoint", insecure)
            .unwrap_or_default(),
        token_endpoint: found
            .endpoint("token_endpoint", insecure)
            .unwrap_or_default(),
        revocation_endpoint: found.endpoint("revocation_endpoint", insecure),
        client_id,
        registration,
        token_auth,
        scopes,
    };
    let verifier = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let sign_in_state = random_token();
    let pending = Pending {
        iss_required: found.issues_iss(),
        flow,
    };
    let sealed_secret = match &client_secret {
        Some(secret) => Some(state.credentials.seal(secret)?),
        None => None,
    };
    sqlx::query("delete from oauth_sign_ins where expires_at < now()")
        .execute(&state.db)
        .await?;
    sqlx::query(
        "insert into oauth_sign_ins (state_hash, owner, definition_id, verifier, flow, client_secret, expires_at) \
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(state_hash(&sign_in_state))
    .bind(&user)
    .bind(definition.id)
    .bind(state.credentials.seal(&verifier)?)
    .bind(sqlx::types::Json(&pending))
    .bind(sealed_secret)
    .bind(Utc::now() + PENDING_FOR)
    .execute(&state.db)
    .await?;
    let mut authorize = url::Url::parse(&pending.flow.authorization_endpoint)
        .map_err(|e| bad_request(format!("its authorization endpoint doesn't parse: {e}")))?;
    {
        let mut query = authorize.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &pending.flow.client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("state", &sign_in_state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &pending.flow.resource);
        if !pending.flow.scopes.is_empty() {
            query.append_pair("scope", &pending.flow.scopes.join(" "));
        }
    }
    tracing::info!(owner = %user, definition = %definition.id, issuer = %pending.flow.issuer, registration = ?pending.flow.registration, "an OAuth sign-in started");
    Ok(Json(json!({"authorize_url": String::from(authorize)})))
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    iss: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Back to Settings, saying how the sign-in to `definition` went.
fn back(definition: Option<Uuid>, result: Result<(), String>) -> Response {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair(
        "oauth",
        &definition.map(|id| id.to_string()).unwrap_or_default(),
    );
    match result {
        Ok(()) => query.append_pair("result", "signed-in"),
        Err(why) => query.append_pair("error", &why),
    };
    Redirect::to(&format!("/settings?{}", query.finish())).into_response()
}

#[derive(sqlx::FromRow)]
struct PendingRow {
    definition_id: Uuid,
    verifier: Vec<u8>,
    flow: sqlx::types::Json<Pending>,
    client_secret: Option<Vec<u8>>,
}

/// `GET /oauth/callback`: the owner's browser back from the authorization server, signed in to sloppod. Finishes the
/// sign-in it started, and sends the browser back to Settings.
pub async fn callback(
    State(state): State<AppState>,
    User(user): User,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(public_url) = state.config.public_url.clone() else {
        return back(None, Err(NO_PUBLIC_URL.into()));
    };
    // The state first: nothing else in the answer is read for one that isn't this user's, unused and in time.
    let Some(sign_in_state) = query.state.as_deref().filter(|s| !s.is_empty()) else {
        return back(None, Err("the answer has no state".into()));
    };
    let taken: Result<Option<PendingRow>, sqlx::Error> = sqlx::query_as(
        "delete from oauth_sign_ins where state_hash = $1 and owner = $2 and expires_at > now() \
         returning definition_id, verifier, flow, client_secret",
    )
    .bind(state_hash(sign_in_state))
    .bind(&user)
    .fetch_optional(&state.db)
    .await;
    let pending = match taken {
        Ok(Some(pending)) => pending,
        Ok(None) => {
            return back(
                None,
                Err("that sign-in is unknown, expired or already used: start it again".into()),
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "taking a pending OAuth sign-in");
            return back(None, Err("the sign-in couldn't be read back".into()));
        }
    };
    let definition = pending.definition_id;
    let result = finish(&state, &user, &public_url, pending, &query).await;
    if let Err(why) = &result {
        tracing::info!(owner = %user, %definition, reason = %why, "an OAuth sign-in failed");
    }
    back(Some(definition), result)
}

async fn finish(
    state: &AppState,
    user: &str,
    public_url: &str,
    pending: PendingRow,
    query: &CallbackQuery,
) -> Result<(), String> {
    let Pending { flow, iss_required } = pending.flow.0;
    // RFC 9207: an answer from another authorization server is refused, its error unread.
    match query.iss.as_deref() {
        Some(iss) if iss != flow.issuer => {
            return Err(format!(
                "the answer says it's from {iss}, not {}, which the sign-in went to",
                flow.issuer
            ));
        }
        None if iss_required => {
            return Err(format!(
                "the answer doesn't say it's from {}, which says it always does",
                flow.issuer
            ));
        }
        _ => {}
    }
    if let Some(error) = &query.error {
        return Err(match &query.error_description {
            Some(description) => format!("{} said {error}: {description}", flow.issuer),
            None => format!("{} said {error}", flow.issuer),
        });
    }
    let code = query
        .code
        .as_deref()
        .filter(|c| !c.is_empty())
        .ok_or("the answer has no code")?;
    let internal = |e: anyhow::Error| {
        tracing::error!(error = %format!("{e:#}"), "finishing an OAuth sign-in");
        "sloppod couldn't finish the sign-in".to_owned()
    };
    let verifier = state
        .credentials
        .unseal(&pending.verifier)
        .map_err(internal)?;
    let client_secret = match &pending.client_secret {
        Some(sealed) => Some(state.credentials.unseal(sealed).map_err(internal)?),
        None => None,
    };
    let redirect = redirect_uri(public_url);
    let issued = token_request(
        &state.reach,
        &flow.token_endpoint,
        &flow.client_id,
        flow.token_auth,
        client_secret.as_deref(),
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
            ("resource", &flow.resource),
        ],
    )
    .await
    .map_err(|e| match e {
        TokenError::Refused { .. } => format!("{} refused the sign-in: {e}", flow.issuer),
        TokenError::Transient(why) => why,
    })?;
    // The definition may have been deleted or moved while the owner signed in.
    let (definition, url) = self::definition(state, user, flow.definition)
        .await
        .map_err(|_| "the capability is gone".to_owned())?;
    let url = url.map_err(|why| format!("the server {why}"))?;
    if !same_resource(&flow.resource, &url) {
        return Err(format!(
            "the server moved to {url} while you signed in to {}: sign in again",
            flow.resource
        ));
    }
    let row = state
        .credentials
        .signed_in(
            user,
            &definition.name,
            &flow,
            issued,
            client_secret.as_deref(),
        )
        .await
        .map_err(internal)?;
    crate::definitions::set_credential(&state.db, user, definition.id, Some(row.id))
        .await
        .map_err(|e| internal(e.into()))?;
    tracing::info!(owner = %user, definition = %definition.id, credential = %row.id, issuer = %flow.issuer, "signed in to an MCP server");
    Ok(())
}

/// The sign-ins of the owner's that have lapsed, for the dashboard's Needs you: the credential, its definition and
/// its name, and when and why.
pub async fn lapsed(state: &AppState, owner: &str) -> anyhow::Result<Vec<Value>> {
    let rows = state.credentials.signed_out_oauth(owner).await?;
    let mut lapsed = Vec::new();
    for row in rows {
        let Some((at, reason)) = crate::credentials::signed_out(&row) else {
            continue;
        };
        let Some(flow) = oauth_flow(&row) else {
            continue;
        };
        let Some(definition) = crate::definitions::get(&state.db, owner, flow.definition).await?
        else {
            continue;
        };
        if definition.credential_id != Some(row.id) {
            continue;
        }
        lapsed.push(json!({
            "credential": row.id,
            "definition": definition.id,
            "name": definition.name,
            "signed_out": {"at": at, "reason": reason},
        }));
    }
    Ok(lapsed)
}

/// For `list_grants`: a line for each server the session is granted whose sign-in has lapsed.
pub async fn lapsed_lines(
    state: &AppState,
    owner: &str,
    grants: &[sloppod_contracts::Grant],
) -> anyhow::Result<Vec<String>> {
    Ok(lapsed(state, owner)
        .await?
        .into_iter()
        .filter(|l| {
            grants.iter().any(|g| {
                g.params.get("definition") == Some(&l["definition"])
                    && Some(g.capability.as_str()) == l["name"].as_str()
            })
        })
        .map(|l| {
            format!(
                "The {} server's sign-in has lapsed ({}): its tools fail until the owner signs in to it again in Settings.",
                l["name"].as_str().unwrap_or_default(),
                l["signed_out"]["reason"].as_str().unwrap_or_default()
            )
        })
        .collect())
}

#[cfg(test)]
#[path = "oauth_tests.rs"]
mod tests;
