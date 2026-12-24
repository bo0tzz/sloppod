//! The preview origin (ADR 34): what a session serves on a port, opened by its owner on a host of its own under the
//! configured domain, `<first 12 hex digits of the session id>-<port>.<domain>`, served on a port of the runtime's
//! own (`previews_listen`) and never beside the API.
//!
//! The owner logs in there with a one-time token the UI mints on its own origin (`POST
//! /api/v1/sessions/{id}/previews`), which `/_sloppod/auth` on the preview host trades for a host-only cookie. Every
//! request is checked against that login, then passed to the port in the session's pod over a stream (`proxy`).
//! Paths under `/_sloppod/` are the runtime's.

mod files;
mod proxy;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Form, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sloppod_protocol::api::Phase;
use sloppod_session::agent::StreamRefused;
use sloppod_state::streams::DialbackError;
use sqlx::PgPool;
use uuid::Uuid;

use crate::api::{ApiError, ApiResult, bad_request, not_found};
use crate::streams::StreamError;
use crate::users::User;
use crate::{AppState, db};

pub use proxy::Io;
pub use sloppod_db::previews::{Login, holds};

/// The login cookie. `__Host-` makes it host-only, so a sibling preview host can't plant one for the parent domain.
pub const COOKIE: &str = "__Host-sloppod-preview";
/// How long a token can be traded for a login.
const TOKEN_FOR: Duration = Duration::from_secs(30);
/// How long a login lasts, from its token: no sliding.
const LOGIN_FOR: Duration = Duration::from_secs(12 * 60 * 60);
/// How often preview traffic touches its session's `active_at`, at most.
const TOUCH_EVERY: Duration = Duration::from_secs(60);
/// How often a login that opened a WebSocket is checked again, so ending it closes the WebSocket.
const RECHECK: Duration = Duration::from_secs(30);
/// The runtime's paths on a preview host.
const OURS: &str = "/_sloppod/";
const AUTH: &str = "/_sloppod/auth";
const WAKE: &str = "/_sloppod/wake";
/// How many hex digits of the session's id a host names.
const PREFIX: usize = 12;
/// The label after the prefix that names the files host rather than a port.
const FILES: &str = "files";

/// A port's host: `<first 12 hex digits of the session id>-<port>.<domain>`.
pub fn host_for(domain: &str, session: Uuid, port: u16) -> String {
    format!("{}-{port}.{domain}", prefix(session))
}

/// The session's files host, `<first 12 hex digits of the session id>-files.<domain>`, which serves what it showed.
pub fn files_host(domain: &str, session: Uuid) -> String {
    format!("{}-{FILES}.{domain}", prefix(session))
}

fn prefix(session: Uuid) -> String {
    session.simple().to_string()[..PREFIX].to_owned()
}

/// What a preview host serves: one of the session's ports, or the files it showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Port(u16),
    Files,
}

/// What a preview host names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The first 12 hex digits of the session's id.
    pub prefix: String,
    pub target: Target,
}

/// What `host` (as a request names it, a port after it or not) names under `domain`, if it's a preview host there.
pub fn parse_host(domain: &str, host: &str) -> Option<Named> {
    let host = host.to_ascii_lowercase();
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => &host,
    };
    let label = host.strip_suffix(domain)?.strip_suffix('.')?;
    let (prefix, rest) = label.split_once('-')?;
    let target = match rest {
        FILES => Target::Files,
        port => {
            let numeral = port.parse::<u16>().ok().filter(|p| *p != 0)?;
            (numeral.to_string() == port).then_some(Target::Port(numeral))?
        }
    };
    let hex = prefix.len() == PREFIX
        && prefix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    hex.then(|| Named {
        prefix: prefix.to_owned(),
        target,
    })
}

/// The host a request was made to: its `Host`, or for HTTP/2 its authority. Without its port, lowercased.
fn request_host(request: &Request) -> Option<String> {
    let given = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| request.uri().authority().map(|a| a.to_string()))?;
    let given = given.to_ascii_lowercase();
    Some(match given.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name.to_owned(),
        _ => given,
    })
}

/// Where a login may land: a path on its own host, never another host's (`//evil.example`).
fn landing(path: &str) -> Option<String> {
    let fine = path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && path.len() <= 2048
        && !path.chars().any(|c| c.is_control() || c.is_whitespace());
    fine.then(|| path.to_owned())
}

fn random_secret() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn expires(after: Duration) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::from_std(after).expect("a short duration")
}

/// What a token was minted for.
pub struct Mint<'a> {
    pub owner: &'a str,
    pub session: Uuid,
    pub host: &'a str,
    pub path: &'a str,
    pub ui_origin: &'a str,
}

/// Mints a one-time token for a login on a preview host, returning the token; only its hash is kept.
pub async fn mint_token(db: &PgPool, mint: Mint<'_>) -> sqlx::Result<String> {
    sqlx::query("delete from preview_tokens where expires_at < now()")
        .execute(db)
        .await?;
    sqlx::query("delete from preview_logins where expires_at < now()")
        .execute(db)
        .await?;
    let token = random_secret();
    sqlx::query(
        "insert into preview_tokens (token_hash, owner, session_id, host, path, ui_origin, expires_at) \
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(hash(&token))
    .bind(mint.owner)
    .bind(mint.session)
    .bind(mint.host)
    .bind(mint.path)
    .bind(mint.ui_origin)
    .bind(expires(TOKEN_FOR))
    .execute(db)
    .await?;
    Ok(token)
}

#[derive(sqlx::FromRow)]
struct TokenRow {
    owner: String,
    session_id: Uuid,
    host: String,
    path: String,
    ui_origin: String,
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// Trades a token for a login on `host`, returning the cookie's value and where to land. The token is used up
/// whatever the answer: one that's expired, for another host, or whose session its owner no longer has, logs no one
/// in.
pub async fn consume_token(
    db: &PgPool,
    token: &str,
    host: &str,
) -> sqlx::Result<Option<(String, String)>> {
    let hash_of_token = hash(token);
    // Whose it is, unlocked, to take the owner's and session's locks before it's used up: ending the owner's logins,
    // or the session's on deleting or archiving it, then waits for this login or finds it made.
    let Some((owner, session)): Option<(String, Uuid)> =
        sqlx::query_as("select owner, session_id from preview_tokens where token_hash = $1")
            .bind(&hash_of_token)
            .fetch_optional(db)
            .await?
    else {
        return Ok(None);
    };
    let mut tx = db.begin().await?;
    db::lock_owner_previews(&mut tx, &owner).await?;
    db::lock_session_previews(&mut tx, session).await?;
    let row: Option<TokenRow> = sqlx::query_as(
        "delete from preview_tokens where token_hash = $1 \
         returning owner, session_id, host, path, ui_origin, expires_at",
    )
    .bind(&hash_of_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row.filter(|r| r.host == host && r.expires_at > chrono::Utc::now()) else {
        tx.commit().await?;
        return Ok(None);
    };
    // Read once the locks are held, in the same transaction: a delete or archive that ended the session's logins has
    // committed by then.
    let open: bool = sqlx::query_scalar(
        "select exists (select 1 from sessions where id = $1 and owner = $2 \
         and deleted_at is null and archived_at is null)",
    )
    .bind(row.session_id)
    .bind(&row.owner)
    .fetch_one(&mut *tx)
    .await?;
    if !open {
        tx.commit().await?;
        return Ok(None);
    }
    let id = random_secret();
    sqlx::query(
        "insert into preview_logins (id_hash, owner, session_id, host, ui_origin, expires_at) \
         values ($1, $2, $3, $4, $5, $6)",
    )
    .bind(hash(&id))
    .bind(&row.owner)
    .bind(row.session_id)
    .bind(&row.host)
    .bind(&row.ui_origin)
    .bind(expires(LOGIN_FOR))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((id, row.path)))
}

/// Returns once `login` no longer holds: at its expiry, by a timer of its own that no check of the database holds up,
/// or at the first check after it was ended, which reads the database, so an ending on any replica counts. What a login
/// opened for longer than a request, a WebSocket, ends then.
pub async fn until_ended(previews: &Previews, login: &Login) {
    let left = (login.expires_at - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    let ended = async {
        loop {
            tokio::time::sleep(previews.0.recheck).await;
            match holds(&previews.0.db, login).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => tracing::warn!(error = %e, "checking that a preview login still holds"),
            }
        }
    };
    tokio::select! {
        () = tokio::time::sleep(left) => {}
        () = ended => {}
    }
}

/// Whether a session can have preview logins: not deleted or archived, which end them.
fn previewable(session: &db::SessionRow) -> bool {
    session.deleted_at.is_none() && session.archived_at.is_none()
}

/// The values of the login cookie a request carries.
fn login_cookies(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE)
        .map(|(_, value)| value)
}

/// The login a request on `host` carries, with its session, if it holds: unexpired, for this host, and for a session
/// that still exists and that the login's owner still owns.
pub async fn login(
    db: &PgPool,
    headers: &HeaderMap,
    host: &str,
    named: &Named,
) -> sqlx::Result<Option<(Login, db::SessionRow)>> {
    for value in login_cookies(headers) {
        let found: Option<Login> = sqlx::query_as(
            "select id_hash, owner, session_id, host, ui_origin, expires_at from preview_logins \
             where id_hash = $1 and expires_at > now()",
        )
        .bind(hash(value))
        .fetch_optional(db)
        .await?;
        let Some(login) = found else { continue };
        if login.host != host || prefix(login.session_id) != named.prefix {
            continue;
        }
        let Some(session) = db::owned_session(db, login.session_id, &login.owner)
            .await?
            .filter(previewable)
        else {
            continue;
        };
        return Ok(Some((login, session)));
    }
    Ok(None)
}

/// Whether a request comes from another origin than `host`'s own, by `Sec-Fetch-Site` and, for a write, `Origin`.
/// SameSite is about site, not origin, so this is what keeps one preview host (or the UI) from using the user's login
/// on another. Only a cross-origin navigation that reads (`GET`, `HEAD`) is let through: a link or the pane's frame.
/// A form posted from another origin is a navigation too, and is refused, and so is a WebSocket handshake. A browser that sends neither header is let
/// through.
fn cross_origin(method: &Method, headers: &HeaderMap, host: &str) -> bool {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let reads = matches!(*method, Method::GET | Method::HEAD);
    let by_fetch = match get("sec-fetch-site") {
        None | Some("same-origin") => false,
        Some(_) => !(reads && get("sec-fetch-mode") == Some("navigate")),
    };
    // A WebSocket handshake is a GET that opens a channel both ways, and browsers send it with `Origin` but not always
    // with `Sec-Fetch-*`: a write, as for the API's check.
    let writes = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        || proxy::is_upgrade(headers);
    let by_origin = writes
        && get(header::ORIGIN.as_str())
            .is_some_and(|origin| !origin.eq_ignore_ascii_case(&format!("https://{host}")));
    by_fetch || by_origin
}

/// Why a session's port couldn't be reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreachable {
    /// The pod is starting.
    Starting,
    /// The session's link is down.
    Unlinked,
    /// Nothing listens on the port; why, as the supervisor said.
    NotListening(String),
    /// Anything else, in words for the user.
    Other(String),
}

/// What the preview origin needs of the session pods: a stream to a port, and waking a session.
#[async_trait]
pub trait Pods: Send + Sync + 'static {
    async fn open(&self, session: Uuid, port: u16) -> Result<Io, Unreachable>;
    /// Wakes the login's session for its press of Wake, if the login still holds and the session may be woken from a
    /// preview at the moment it would wake.
    async fn wake(&self, login: &Login) -> Result<(), String>;
}

/// The runtime's own pods, through their supervisors' streams.
pub struct LivePods(pub AppState);

#[async_trait]
impl Pods for LivePods {
    async fn open(&self, session: Uuid, port: u16) -> Result<Io, Unreachable> {
        match crate::streams::open_port(&self.0, session, port).await {
            Ok(stream) => Ok(Box::new(stream)),
            Err(StreamError::Refused(StreamRefused::Starting)) => Err(Unreachable::Starting),
            Err(StreamError::Refused(StreamRefused::Unlinked)) => Err(Unreachable::Unlinked),
            Err(StreamError::Dialback(DialbackError::Failed(why))) => {
                Err(Unreachable::NotListening(why))
            }
            Err(e) => Err(Unreachable::Other(e.to_string())),
        }
    }

    async fn wake(&self, login: &Login) -> Result<(), String> {
        let state = &self.0;
        let failed = |e: sqlx::Error| e.to_string();
        let session = match holds(&state.db, login).await.map_err(failed)? {
            true => db::owned_session(&state.db, login.session_id, &login.owner)
                .await
                .map_err(failed)?
                .filter(previewable),
            false => None,
        };
        let Some(session) = session else {
            return Err("the preview's login has ended".into());
        };
        if session.archive_requested_at.is_some() {
            return Err("it's being archived; resume it from sloppod".into());
        }
        match crate::lifecycle::wake_from_preview(state, &session, login).await {
            Ok(true) => {
                // Woken by hand, it stays up while it waits (#72).
                sloppod_db::waits::set_parks(&state.db, session.id, false)
                    .await
                    .map_err(failed)
            }
            // Up already, or archived meanwhile, which the page it goes back to shows.
            Ok(false) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The preview origin's state.
#[derive(Clone)]
pub struct Previews(Arc<Shared>);

pub struct Shared {
    domain: String,
    db: PgPool,
    pods: Arc<dyn Pods>,
    /// What sessions showed, which the files host serves.
    shown: crate::shown::Shown,
    /// Where publications' snapshots are, which the files host serves to their owners to review.
    blobs: std::sync::Arc<dyn sloppod_contracts::blob::BlobStore>,
    /// The viewers' build, which the files host serves (`files::VIEW`); none in tests that don't need it.
    viewers: Option<std::path::PathBuf>,
    pool: proxy::Pool,
    /// How often a login that opened a WebSocket is checked again.
    recheck: Duration,
    /// When preview traffic last touched each session's `active_at`.
    touched: Mutex<HashMap<Uuid, Instant>>,
}

impl Previews {
    pub fn new(
        domain: String,
        db: PgPool,
        pods: Arc<dyn Pods>,
        shown: crate::shown::Shown,
        blobs: std::sync::Arc<dyn sloppod_contracts::blob::BlobStore>,
    ) -> Self {
        Self::of(Shared {
            domain,
            db,
            pods,
            shown,
            blobs,
            viewers: None,
            pool: proxy::Pool::default(),
            recheck: RECHECK,
            touched: Mutex::default(),
        })
    }

    fn of(shared: Shared) -> Self {
        let shared = Arc::new(shared);
        proxy::Pool::sweep(Arc::downgrade(&shared));
        Self(shared)
    }

    pub fn with_viewers(self, dir: std::path::PathBuf) -> Self {
        let mut shared = Arc::try_unwrap(self.0).ok().expect("not shared yet");
        shared.viewers = Some(dir);
        Self::of(shared)
    }

    /// Checks logins that opened WebSockets this often rather than every 30 seconds.
    #[cfg(test)]
    pub fn rechecking(self, every: Duration) -> Self {
        let mut shared = Arc::try_unwrap(self.0).ok().expect("not shared yet");
        shared.recheck = every;
        Self::of(shared)
    }

    /// The server for preview hosts: every path, every method.
    pub fn router(self) -> Router {
        Router::new().fallback(serve).with_state(self)
    }

    /// Notes the user's use of what the session serves on its row, as activity for the lifecycle (ADR 25), at most
    /// once a minute.
    async fn touch(&self, session: Uuid) {
        {
            let mut touched = self.0.touched.lock().expect("touched lock");
            let now = Instant::now();
            if touched
                .get(&session)
                .is_some_and(|at| now.duration_since(*at) < TOUCH_EVERY)
            {
                return;
            }
            touched.retain(|_, at| now.duration_since(*at) < TOUCH_EVERY);
            touched.insert(session, now);
        }
        if let Err(e) = sqlx::query(
            "update sessions set active_at = now() where id = $1 and active_at < now() - interval '1 minute'",
        )
        .bind(session)
        .execute(&self.0.db)
        .await
        {
            tracing::warn!(%session, error = %e, "noting preview traffic as the session's activity");
        }
    }
}

async fn serve(State(previews): State<Previews>, request: Request) -> Response {
    let Some(host) = request_host(&request) else {
        return (StatusCode::NOT_FOUND, "sloppod: not a preview host").into_response();
    };
    let Some(named) = parse_host(&previews.0.domain, &host) else {
        return (StatusCode::NOT_FOUND, "sloppod: not a preview host").into_response();
    };
    // No service worker is ever installed on a preview host: it would see the next login's token, and could fake the
    // runtime's pages.
    if request
        .headers()
        .get("service-worker")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"script"))
    {
        return (
            StatusCode::FORBIDDEN,
            "sloppod: service workers aren't allowed on preview hosts",
        )
            .into_response();
    }
    let path = request.uri().path();
    if path == AUTH {
        return auth(&previews, &host, request).await;
    }
    if path == WAKE {
        return wake(&previews, &host, &named, request).await;
    }
    if path.starts_with(OURS) && !(named.target == Target::Files && files::is_viewer(path)) {
        return (StatusCode::NOT_FOUND, "sloppod: no such page").into_response();
    }
    let (login, session) = match login(&previews.0.db, request.headers(), &host, &named).await {
        Ok(Some(found)) => found,
        Ok(None) => return refused(),
        Err(e) => return failed(e),
    };
    if cross_origin(request.method(), request.headers(), &host) {
        return (
            StatusCode::FORBIDDEN,
            "sloppod: a preview host takes requests from its own pages only",
        )
            .into_response();
    }
    let port = match named.target {
        Target::Port(port) => port,
        Target::Files => return files::serve(&previews, &login, request).await,
    };
    let back = request
        .uri()
        .path_and_query()
        .map_or("/".to_owned(), |p| p.to_string());
    if matches!(session.phase(), Phase::Parked | Phase::Stopped) {
        return parked(&login, &back);
    }
    previews.touch(session.id).await;
    match proxy::forward(&previews, &login, port, &host, request).await {
        Ok(response) => response,
        Err(Unreachable::Starting) => page(
            &login,
            StatusCode::SERVICE_UNAVAILABLE,
            "The session is starting",
            "<p>This page reloads by itself once it's up.</p>",
            true,
        ),
        Err(Unreachable::Unlinked) => page(
            &login,
            StatusCode::SERVICE_UNAVAILABLE,
            "The session can't be reached right now",
            "<p>Its pod isn't connected to sloppod. This page tries again by itself.</p>",
            true,
        ),
        Err(Unreachable::NotListening(why)) => page(
            &login,
            StatusCode::BAD_GATEWAY,
            &format!("Nothing is listening on port {port} in the session"),
            &format!(
                "<p>{}</p><p>Reload once the server is up.</p>",
                escape(&why)
            ),
            false,
        ),
        Err(Unreachable::Other(why)) => page(
            &login,
            StatusCode::BAD_GATEWAY,
            "The session's port can't be reached",
            &format!("<p>{}</p>", escape(&why)),
            false,
        ),
    }
}

#[derive(Deserialize)]
struct AuthQuery {
    token: Option<String>,
}

/// `GET /_sloppod/auth?token=…`: trades a token for the login cookie, and lands where the token says.
async fn auth(previews: &Previews, host: &str, request: Request) -> Response {
    if request.method() != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let token = Query::<AuthQuery>::try_from_uri(request.uri())
        .ok()
        .and_then(|q| q.0.token)
        .unwrap_or_default();
    let (id, path) = match consume_token(&previews.0.db, &token, host).await {
        Ok(Some(found)) => found,
        Ok(None) => return refused(),
        Err(e) => return failed(e),
    };
    let cookie = format!(
        "{COOKIE}={id}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax",
        LOGIN_FOR.as_secs()
    );
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&path).unwrap_or(HeaderValue::from_static("/")),
    );
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("the cookie is ASCII"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct WakeForm {
    path: Option<String>,
}

/// `POST /_sloppod/wake`, the parked page's form: wakes the session as the session menu does, then goes back to the
/// page it was on, which says the session is starting until the port answers.
async fn wake(previews: &Previews, host: &str, named: &Named, request: Request) -> Response {
    if request.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let own = format!("https://{host}");
    let (from_here, pressed) = {
        let get = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
        let from_here = get(header::ORIGIN.as_str()).is_some_and(|o| o.eq_ignore_ascii_case(&own));
        // The user's own press of the button: a navigation the browser marks as user-activated. A script on the preview
        // origin (the app, still open after its session parked) can post with the same Origin and cookie, but a `fetch`
        // isn't a navigation and a form it submits by itself isn't user-activated, and it can't set these headers.
        let pressed =
            get("sec-fetch-mode") == Some("navigate") && get("sec-fetch-user") == Some("?1");
        (from_here, pressed)
    };
    if !from_here || !pressed {
        return (
            StatusCode::FORBIDDEN,
            "sloppod: only pressing Wake on the parked page wakes the session; or wake it from sloppod",
        )
            .into_response();
    }
    // The form first: a body that takes its time can't carry a login checked before it past the login's end.
    let headers = request.headers().clone();
    let back = match Form::<WakeForm>::from_request(request, &()).await {
        Ok(Form(form)) => form.path.as_deref().and_then(landing),
        Err(_) => None,
    }
    .unwrap_or_else(|| "/".to_owned());
    let login = match login(&previews.0.db, &headers, host, named).await {
        Ok(Some((login, _))) => login,
        Ok(None) => return refused(),
        Err(e) => return failed(e),
    };
    if let Err(why) = previews.0.pods.wake(&login).await {
        return page(
            &login,
            StatusCode::CONFLICT,
            "The session couldn't be woken",
            &format!("<p>{}</p>", escape(&why)),
            false,
        );
    }
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::from_str(&back).unwrap_or(HeaderValue::from_static("/")),
    );
    response
}

/// The page for a parked or stopped session's port: a Wake button, never a wake by itself, or a preview left open in
/// a tab would keep the session up.
fn parked(login: &Login, back: &str) -> Response {
    page(
        login,
        StatusCode::SERVICE_UNAVAILABLE,
        "The session is parked",
        &format!(
            "<p>Wake it to open what it serves.</p>\
             <form method=\"post\" action=\"{WAKE}\"><input type=\"hidden\" name=\"path\" value=\"{}\">\
             <button type=\"submit\">Wake</button></form>",
            escape(back)
        ),
        false,
    )
}

/// The page for a request without a login that holds.
fn refused() -> Response {
    runtime_page(
        None,
        StatusCode::FORBIDDEN,
        "Open this preview from sloppod",
        "<p>You're not logged in here, or the link has been used. Open the preview again from its session in \
         sloppod.</p>",
        false,
    )
}

fn failed(e: sqlx::Error) -> Response {
    tracing::error!(error = %e, "a preview request");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "sloppod: an internal error; the runtime logged it",
    )
        .into_response()
}

fn page(login: &Login, status: StatusCode, title: &str, body: &str, refresh: bool) -> Response {
    runtime_page(Some(&login.ui_origin), status, title, body, refresh)
}

/// One of the runtime's own pages on a preview host: no scripts, framed only by the login's UI, if there is one.
fn runtime_page(
    ui_origin: Option<&str>,
    status: StatusCode,
    title: &str,
    body: &str,
    refresh: bool,
) -> Response {
    let refresh = if refresh {
        "<meta http-equiv=\"refresh\" content=\"3\">"
    } else {
        ""
    };
    let title = escape(title);
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">{refresh}<title>{title}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem}}</style>\
         </head><body><h1>{title}</h1>{body}</body></html>"
    );
    let mut policy =
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'"
            .to_owned();
    if let Some(origin) = ui_origin {
        policy.push_str(&format!("; frame-ancestors {origin}"));
    }
    let mut response = (status, html).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[derive(Deserialize)]
pub struct MintBody {
    port: Option<u16>,
    #[serde(default)]
    files: bool,
    path: Option<String>,
}

/// `POST /api/v1/sessions/{id}/previews`: a one-time login URL for one of the session's ports (`{port}`), or for its
/// files host (`{files: true}`), on the preview domain, for the UI to open within 30 seconds.
pub async fn mint(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<MintBody>,
) -> ApiResult<Json<Value>> {
    let Some(domain) = state.config.preview_domain.as_deref() else {
        return Err(ApiError::conflict(
            "previews are off: the deployment has no preview domain",
        ));
    };
    let target = match (body.port, body.files) {
        (Some(0), _) => return Err(bad_request("port must be 1 to 65535")),
        (Some(port), false) => Target::Port(port),
        (None, true) => Target::Files,
        _ => return Err(bad_request("give a `port`, or `files: true`")),
    };
    let path = match body.path.as_deref() {
        None => "/".to_owned(),
        Some(path) => landing(path).ok_or_else(|| {
            bad_request("path must be a path on the preview host, starting with a single /")
        })?,
    };
    let session = db::owned_session(&state.db, id, &user)
        .await?
        .filter(|s| s.deleted_at.is_none())
        .ok_or_else(not_found)?;
    if session.archived_at.is_some() {
        return Err(ApiError::conflict(
            "the session is archived: wake it to open what it serves",
        ));
    }
    let ui_origin = crate::origin::of_request(&headers)
        .ok_or_else(|| bad_request("the request names no origin a preview can be framed by"))?;
    let host = match target {
        Target::Port(port) => host_for(domain, session.id, port),
        Target::Files => files_host(domain, session.id),
    };
    let token = mint_token(
        &state.db,
        Mint {
            owner: &user,
            session: session.id,
            host: &host,
            path: &path,
            ui_origin: &ui_origin,
        },
    )
    .await?;
    Ok(Json(
        json!({"url": format!("https://{host}{AUTH}?token={token}")}),
    ))
}

/// `DELETE /api/v1/previews/logins`: ends all of the user's preview logins, from Settings.
pub async fn end_logins(State(state): State<AppState>, User(user): User) -> ApiResult<StatusCode> {
    end_all(&state.db, &user).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Ends all of `owner`'s preview logins, and their tokens not yet used.
pub async fn end_all(db: &PgPool, owner: &str) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    db::lock_owner_previews(&mut tx, owner).await?;
    sqlx::query("delete from preview_tokens where owner = $1")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from preview_logins where owner = $1")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}
