//! Shown files published at public links (ADR 34, 2026-12-21), for people with no sloppod login.
//!
//! Each publication is the owner's decision on exactly the bytes that go out: the agent proposes one
//! (`propose_publish`, or `show_user {publish: true}`), which freezes the file as a snapshot in the blob store
//! (`published/<snapshot>`), and approving it publishes that snapshot, never a later read. The owner can also publish a
//! shown file from its card. Publishing the same file again moves its live link onto the new snapshot; revoking ends
//! the link for good. The link is `/public/<token>/<name>`: the token is 32 random bytes, found by its SHA-256 and kept
//! sealed with the master key so the owner can copy the link again. The agent hears of the link in a notice when it's
//! published, by its proposal or from the card, and that it's gone when the owner revokes it or it expires (ADR 34,
//! 2026-12-22): notices are the session's transcript, not the proposal's result.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_contracts::{Error, Manifest, ProposalKind, SessionContext, ToolSpec};
use sloppod_db::publications::{self as records, Publication, Snapshot, Which};
use sloppod_protocol::api;
use sqlx::PgPool;
use uuid::Uuid;

use crate::api::ApiError;
use crate::credentials::Credentials;
use crate::users::User;
use crate::{AppState, db};

pub const KIND: &str = "sloppod.shown.publish";
/// The agent's tool, which the MCP server lists and handles itself: it freezes the file before proposing it.
pub const TOOL: &str = "propose_publish";
/// The kind's own tool, never listed: its `prepare` refuses, since only the runtime makes the snapshot a payload names.
pub const KIND_TOOL: &str = "propose_publish.prepared";
/// The path public links are under, on the main `http` listener.
pub const PREFIX: &str = "/public";
/// The policy a published file is served with on the UI's host: no scripts, no requests, an opaque origin; images
/// inline and inline styles only, for display.
pub const CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox";
/// The policy on a publish host of its own (ADR 34, 2026-12-22): the page's own inline scripts run, still in an opaque
/// origin with no fetches. WebRTC, which today's browsers don't let CSP stop, is the gap previews have too.
pub const SCRIPTED_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; img-src data:; style-src 'unsafe-inline'; webrtc 'block'; sandbox allow-scripts";
/// How long a snapshot nothing names yet is kept: it's recorded just before the proposal that names it.
const SNAPSHOT_GRACE: chrono::Duration = chrono::Duration::hours(1);
/// Requests a client address may make of public links in a window, on each replica.
const RATE: u32 = 120;
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// A new link's token: 32 random bytes, URL-safe base64.
fn new_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Where public links point: `SLOPPOD_PUBLISH_URL`, else `SLOPPOD_PUBLIC_URL`, else the UI's own origin (empty: the
/// link is a path).
pub fn base(config: &crate::config::Config) -> &str {
    config
        .publish_url
        .as_deref()
        .or(config.public_url.as_deref())
        .unwrap_or("")
        .trim_end_matches('/')
}

/// A URL's host name, lowercase, without its port: cookies don't keep ports apart, so neither does this.
fn host_name(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// The host published pages run their scripts on: `SLOPPOD_PUBLISH_URL`'s, when it isn't the UI's (`SLOPPOD_PUBLIC_URL`'s
/// or an allowed origin's). None: scripts stay off, so a page can't put a fake login prompt on the UI's host.
pub fn scripts_host(config: &crate::config::Config) -> Option<String> {
    publish_host(
        config.publish_url.as_deref()?,
        config.public_url.iter().chain(&config.allowed_origins),
    )
}

/// `publish`'s host, unless it's one of the `ui` URLs'.
fn publish_host<S: AsRef<str>>(publish: &str, ui: impl IntoIterator<Item = S>) -> Option<String> {
    let publish = host_name(publish)?;
    let mut ui = ui.into_iter().filter_map(|u| host_name(u.as_ref()));
    (!ui.any(|h| h == publish)).then_some(publish)
}

/// The host a request was made on, lowercase, without its port.
fn request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let authority = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))?;
    host_name(&format!("http://{authority}"))
}

/// Whether HTML or SVG looks like it holds a `<script>` element, which the policy on the UI's host doesn't run: a tag
/// named `script` anywhere, a comment's too, which is why the warning says it may.
fn has_script(content_type: &str, bytes: &[u8]) -> bool {
    matches!(content_type, "text/html" | "image/svg+xml")
        && bytes.windows(8).any(|w| {
            w[..7].eq_ignore_ascii_case(b"<script")
                && (w[7].is_ascii_whitespace() || w[7] == b'>' || w[7] == b'/')
        })
}

/// A publication's link, from its sealed token.
fn link(
    base: &str,
    credentials: &Credentials,
    publication: &Publication,
) -> anyhow::Result<String> {
    let token = credentials
        .vault()
        .decrypt_string(&publication.sealed_token)?;
    const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'~');
    Ok(format!(
        "{base}{PREFIX}/{token}/{}",
        percent_encoding::utf8_percent_encode(&publication.name, SEGMENT)
    ))
}

pub fn to_api(
    base: &str,
    credentials: &Credentials,
    publication: &Publication,
) -> api::Publication {
    let url = match publication.revoked_at {
        Some(_) => String::new(),
        None => link(base, credentials, publication).unwrap_or_else(|e| {
            tracing::warn!(publication = %publication.id, error = %e, "unsealing a publication's token");
            String::new()
        }),
    };
    api::Publication {
        id: publication.id,
        session_id: publication.session_id,
        shown_id: publication.shown_id,
        name: publication.name.clone(),
        url,
        content_type: publication.content_type.clone(),
        size: publication.size as u64,
        created_at: publication.created_at.to_rfc3339(),
        updated_at: publication.updated_at.to_rfc3339(),
        expires_at: publication.expires_at.map(|t| t.to_rfc3339()),
        last_served_at: publication.last_served_at.map(|t| t.to_rfc3339()),
        revoked_at: publication.revoked_at.map(|t| t.to_rfc3339()),
    }
}

/// Where a session's agent hears what became of its files' public links.
#[async_trait]
pub trait Notices: Send + Sync {
    async fn tell(&self, session: Uuid, text: String);
}

/// The hub's notices: information, which doesn't wake a parked session.
pub struct HubNotices(pub Arc<crate::session::Hub>);

#[async_trait]
impl Notices for HubNotices {
    async fn tell(&self, session: Uuid, text: String) {
        self.0.notify_info(session, text).await;
    }
}

/// Who published a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Proposal,
    Owner,
}

/// What `publication` being published at `link` tells its session's agent.
fn published_notice(link: &str, publication: &Publication, updated: bool, by: By) -> String {
    let name = &publication.name;
    match (by, updated) {
        (By::Proposal, false) => format!("sloppod: {name} is published at {link}"),
        (By::Proposal, true) => format!(
            "sloppod: {name} is published again: {link} now serves the file as it was proposed"
        ),
        (By::Owner, false) => format!("sloppod: the user published {name} at {link}"),
        (By::Owner, true) => format!(
            "sloppod: the user published {name} again: {link} now serves the file as it is now"
        ),
    }
}

/// What `publication`'s link ending tells its session's agent.
fn revoked_notice(publication: &Publication, expired: bool) -> String {
    let what = match expired {
        true => "expired",
        false => "was revoked",
    };
    format!(
        "sloppod: {}'s public link {what}; it serves nothing now, so don't offer it again",
        publication.name
    )
}

/// Publications: their snapshots, links and revocations.
#[derive(Clone)]
pub struct Publications {
    db: PgPool,
    blobs: Arc<dyn BlobStore>,
    credentials: Arc<Credentials>,
    quota: u64,
    scripts_host: Option<String>,
    base: String,
    notices: Option<Arc<dyn Notices>>,
}

impl Publications {
    pub fn new(
        db: PgPool,
        blobs: Arc<dyn BlobStore>,
        credentials: Arc<Credentials>,
        quota: u64,
    ) -> Self {
        Self {
            db,
            blobs,
            credentials,
            quota,
            scripts_host: None,
            base: String::new(),
            notices: None,
        }
    }

    /// Tells sessions' agents of their links, which start with `base` ([`base`]), through `notices`.
    pub fn with_notices(mut self, base: &str, notices: Arc<dyn Notices>) -> Self {
        self.base = base.to_owned();
        self.notices = Some(notices);
        self
    }

    /// Runs published pages' scripts when they're requested on `host` ([`scripts_host`]).
    pub fn with_scripts_on(mut self, host: Option<String>) -> Self {
        self.scripts_host = host;
        self
    }

    pub fn of(state: &AppState) -> Self {
        Self::new(
            state.db.clone(),
            state.blobs.clone(),
            state.credentials.clone(),
            state.config.publish_quota,
        )
        .with_scripts_on(scripts_host(&state.config))
        .with_notices(base(&state.config), Arc::new(HubNotices(state.hub.clone())))
    }

    /// Tells the session's agent its file is published, and at which link.
    pub async fn tell_published(&self, publication: &Publication, updated: bool, by: By) {
        let Some(notices) = &self.notices else {
            return;
        };
        match link(&self.base, &self.credentials, publication) {
            Ok(link) => {
                let text = published_notice(&link, publication, updated, by);
                notices.tell(publication.session_id, text).await;
            }
            Err(e) => {
                tracing::warn!(publication = %publication.id, error = %e, "unsealing a publication's token")
            }
        }
    }

    /// Tells the session's agent its file's link has ended.
    pub async fn tell_revoked(&self, publication: &Publication, expired: bool) {
        if let Some(notices) = &self.notices {
            let text = revoked_notice(publication, expired);
            notices.tell(publication.session_id, text).await;
        }
    }

    /// Whether published pages run their scripts at their links.
    pub fn scripts_on(&self) -> bool {
        self.scripts_host.is_some()
    }

    /// Freezes a session's shown file as a snapshot, within its owner's quota; with whether it holds a `<script>`.
    pub async fn freeze(
        &self,
        shown: &crate::shown::Shown,
        session: &db::SessionRow,
        id: Uuid,
    ) -> Result<(Snapshot, bool), String> {
        let (record, content_type, bytes) = shown.frozen(session.id, id).await?;
        let snapshot = Snapshot {
            id: Uuid::now_v7(),
            owner: session.owner.clone(),
            session_id: session.id,
            shown_id: record.id,
            name: record
                .path
                .rsplit('/')
                .next()
                .unwrap_or(&record.path)
                .to_owned(),
            size: bytes.len() as i64,
            created_at: Utc::now(),
            content_type,
        };
        let scripted = has_script(&snapshot.content_type, &bytes);
        // Recorded before it's stored, so the sweep never takes a stored snapshot for one nothing recorded; the record
        // holds its room in the quota, and is let go if storing fails.
        if !records::add_snapshot(&self.db, &snapshot, self.quota)
            .await
            .map_err(internal)?
        {
            return Err(format!(
                "publishing it would take its owner's published files past their quota of {} MiB; they can revoke \
                 publications they no longer need in Settings",
                self.quota / (1024 * 1024)
            ));
        }
        if let Err(e) = self
            .blobs
            .put(&BlobKey::published(snapshot.id), bytes.to_vec())
            .await
        {
            tracing::warn!(session = %session.id, error = %e, "storing a publication's snapshot");
            let _ = records::delete_snapshot(&self.db, snapshot.id).await;
            return Err("sloppod couldn't store it; try again".into());
        }
        Ok((snapshot, scripted))
    }

    /// Publishes a snapshot: at its shown file's live link, or a new one. Fails once the file is retracted.
    pub async fn publish(
        &self,
        snapshot: &Snapshot,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(Publication, bool), String> {
        let shown = sloppod_db::shown::get(&self.db, snapshot.session_id, snapshot.shown_id)
            .await
            .map_err(internal)?
            .ok_or("the shown file is gone")?;
        if shown.retracted_at.is_some() {
            return Err("the agent retracted the file since, so it isn't published".into());
        }
        let session = db::get_session(&self.db, snapshot.session_id)
            .await
            .map_err(internal)?
            .filter(|s| s.deleted_at.is_none())
            .ok_or("its session is deleted")?;
        if session.owner != snapshot.owner {
            return Err("not the session's owner".into());
        }
        let previous = records::live_of_shown(&self.db, snapshot.shown_id)
            .await
            .map_err(internal)?;
        let token = new_token();
        let sealed = self
            .credentials
            .vault()
            .encrypt(token.as_bytes())
            .map_err(|e| {
                tracing::warn!(error = %e, "sealing a publication's token");
                "sloppod couldn't seal its link".to_owned()
            })?;
        let (publication, updated) = records::publish(
            &self.db,
            snapshot,
            records::New {
                id: Uuid::now_v7(),
                token_hash: &token_hash(&token),
                sealed_token: &sealed,
                expires_at,
            },
        )
        .await
        .map_err(internal)?
        .ok_or("the file was retracted, or its session archived or deleted, since, so it isn't published")?;
        if let Some(previous) = previous.filter(|p| p.snapshot_id != snapshot.id && updated) {
            self.drop_snapshot(previous.snapshot_id).await;
        }
        Ok((publication, updated))
    }

    /// The owner publishes a shown file as it is now, with no proposal, and its agent hears of the link.
    pub async fn publish_now(
        &self,
        shown: &crate::shown::Shown,
        session: &db::SessionRow,
        id: Uuid,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Publication, String> {
        let (snapshot, _) = self.freeze(shown, session, id).await?;
        let (publication, updated) = self.publish(&snapshot, expires_at).await?;
        self.tell_published(&publication, updated, By::Owner).await;
        Ok(publication)
    }

    /// The owner revokes a publication, and its agent hears the link is gone.
    pub async fn revoke_by_owner(&self, id: Uuid) -> sqlx::Result<()> {
        for publication in self.revoke(Which::One(id)).await? {
            self.tell_revoked(&publication, false).await;
        }
        Ok(())
    }

    /// Revokes publications and deletes the snapshots they served; the ones it revoked.
    pub async fn revoke(&self, which: Which) -> sqlx::Result<Vec<Publication>> {
        revoke(&self.db, self.blobs.as_ref(), which).await
    }

    async fn drop_snapshot(&self, id: Uuid) {
        drop_snapshot(&self.db, self.blobs.as_ref(), id).await
    }

    /// Revokes expired publications and deletes the snapshots nothing needs, and blobs under `published/` with no
    /// record; how many snapshots it deleted.
    pub async fn sweep(&self) -> anyhow::Result<usize> {
        for publication in records::revoke_expired(&self.db).await? {
            self.drop_snapshot(publication.snapshot_id).await;
            self.tell_revoked(&publication, true).await;
        }
        let mut removed = 0;
        for id in records::unneeded_snapshots(&self.db, SNAPSHOT_GRACE).await? {
            self.drop_snapshot(id).await;
            removed += 1;
        }
        let entries = self.blobs.list(&BlobKey::published_all()).await?;
        let mut keyed = Vec::new();
        for entry in entries {
            let mut parts = entry.key.as_str().split('/').skip(1);
            match (
                parts.next().and_then(|s| s.parse::<Uuid>().ok()),
                parts.next(),
            ) {
                (Some(id), None) => keyed.push((id, entry.key)),
                _ => {
                    tracing::warn!(key = %entry.key, "a blob under published/ that isn't a snapshot")
                }
            }
        }
        let ids: Vec<Uuid> = keyed.iter().map(|(id, _)| *id).collect();
        let recorded: std::collections::HashSet<Uuid> = records::recorded_snapshots(&self.db, &ids)
            .await?
            .into_iter()
            .collect();
        for (id, key) in keyed {
            if !recorded.contains(&id) {
                self.blobs.delete(&key).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Revokes publications and deletes the snapshots they served; the ones it revoked.
pub async fn revoke(
    db: &PgPool,
    blobs: &dyn BlobStore,
    which: Which,
) -> sqlx::Result<Vec<Publication>> {
    let revoked = records::revoke(db, which).await?;
    for publication in &revoked {
        drop_snapshot(db, blobs, publication.snapshot_id).await;
    }
    Ok(revoked)
}

/// Deletes a snapshot, its bytes first, so one whose delete failed is still found by the sweep.
async fn drop_snapshot(db: &PgPool, blobs: &dyn BlobStore, id: Uuid) {
    if let Err(e) = blobs.delete(&BlobKey::published(id)).await {
        tracing::warn!(snapshot = %id, error = %e, "deleting a publication's snapshot");
        return;
    }
    if let Err(e) = records::delete_snapshot(db, id).await {
        tracing::warn!(snapshot = %id, error = %e, "forgetting a publication's snapshot");
    }
}

/// Puts each shown file's live publication on it, for its owner.
pub fn attach(state: &AppState, shown: &mut [api::Shown], live: &[Publication]) {
    let base = base(&state.config);
    for item in shown {
        if let api::Shown::File(file) = item {
            file.publication = live
                .iter()
                .find(|p| p.shown_id == file.id)
                .map(|p| Box::new(to_api(base, &state.credentials, p)));
        }
    }
}

fn internal(e: sqlx::Error) -> String {
    tracing::warn!(error = %e, "a publication's record");
    "sloppod couldn't record it; try again".into()
}

/// The `publish` proposal kind: approving it publishes the snapshot its payload names.
pub struct Publish {
    publications: Publications,
}

impl Publish {
    pub fn new(publications: Publications) -> Self {
        Self { publications }
    }
}

fn expiry(value: &Value) -> Result<Option<DateTime<Utc>>, Error> {
    match value {
        Value::Null => Ok(None),
        Value::String(at) => {
            let at = DateTime::parse_from_rfc3339(at)
                .map_err(|_| Error::new("`expires_at` is a time, RFC 3339"))?
                .with_timezone(&Utc);
            if at <= Utc::now() {
                return Err(Error::new("`expires_at` has to be in the future"));
            }
            Ok(Some(at))
        }
        _ => Err(Error::new("`expires_at` is a time, RFC 3339")),
    }
}

#[async_trait]
impl ProposalKind for Publish {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("sloppod")
    }

    fn kind(&self) -> String {
        KIND.into()
    }

    /// Each publication is the owner's own decision on the bytes that go out.
    fn standing_approvable(&self) -> bool {
        false
    }

    fn summary(&self, payload: &Value) -> String {
        let name = payload["name"].as_str().unwrap_or_default();
        if payload["update"].as_bool() == Some(true) {
            format!("publishing {name} again at its public link")
        } else {
            format!("publishing {name} at a public link")
        }
    }

    fn tool(&self) -> ToolSpec {
        ToolSpec {
            name: KIND_TOOL.into(),
            description: "Listed by the MCP server itself as `propose_publish`, which freezes the file first.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn prepare(
        &self,
        _session: &SessionContext,
        _arguments: Value,
    ) -> sloppod_contracts::Result<Value> {
        Err(Error::new(format!("propose it with `{TOOL}`")))
    }

    async fn prepare_again(
        &self,
        _session: &SessionContext,
        payload: Value,
    ) -> sloppod_contracts::Result<sloppod_contracts::Repinned> {
        Ok(sloppod_contracts::Repinned::Pinned(payload))
    }

    fn proposed_note(&self, payload: &Value) -> Option<String> {
        let mut note: String = match payload["update"].as_bool() {
            Some(true) => "Once approved, its public link serves the file as it is now.".into(),
            _ => "The file is frozen as it is now: approving it publishes these bytes, not a later version.".into(),
        };
        if payload["scripts_off"].as_bool() == Some(true) {
            note.push(' ');
            note.push_str(SCRIPTS_OFF);
        }
        Some(note)
    }

    async fn detail(
        &self,
        _session: &SessionContext,
        payload: &Value,
    ) -> sloppod_contracts::Result<Value> {
        let shown: Uuid = payload["shown"]
            .as_str()
            .unwrap_or_default()
            .parse()
            .map_err(|_| Error::new("no shown file"))?;
        let previous = records::live_of_shown(&self.publications.db, shown)
            .await
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(json!({
            "snapshot": payload["snapshot"],
            "previous_snapshot": previous.as_ref().map(|p| p.snapshot_id),
            "previous_content_type": previous.map(|p| p.content_type),
        }))
    }

    fn edit(&self, payload: &Value, edits: &Value) -> sloppod_contracts::Result<Value> {
        let Some(edits) = edits.as_object().filter(|e| !e.is_empty()) else {
            return Ok(payload.clone());
        };
        if edits.keys().any(|k| k != "expires_at") {
            return Err(Error::new("only `expires_at` can be set on publishing"));
        }
        expiry(&edits["expires_at"])?;
        let mut payload = payload.clone();
        payload["expires_at"] = edits["expires_at"].clone();
        Ok(payload)
    }

    async fn execute(
        &self,
        session: &SessionContext,
        _proposal: Uuid,
        payload: &Value,
    ) -> sloppod_contracts::Result<Value> {
        let id: Uuid = payload["snapshot"]
            .as_str()
            .unwrap_or_default()
            .parse()
            .map_err(|_| Error::new("no snapshot"))?;
        let snapshot = records::snapshot(&self.publications.db, id)
            .await
            .map_err(|e| Error::new(e.to_string()))?
            .filter(|s| s.owner == session.owner && s.session_id.to_string() == session.session_id)
            .ok_or_else(|| Error::new("its snapshot is gone"))?;
        let expires_at = match &payload["expires_at"] {
            Value::String(at) => DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|t| t.with_timezone(&Utc)),
            _ => None,
        };
        let (publication, updated) = self
            .publications
            .publish(&snapshot, expires_at)
            .await
            .map_err(Error::new)?;
        // The link goes to the agent in a notice of its own, not in the result, so the proposal's record doesn't hold it
        // too.
        self.publications
            .tell_published(&publication, updated, By::Proposal)
            .await;
        let message = format!(
            "{} is published (publication {}); its link is in the notice before this one.",
            publication.name, publication.id
        );
        Ok(json!({"message": message, "publication": publication.id}))
    }
}

/// Said of a page with a `<script>` when published pages run none.
const SCRIPTS_OFF: &str = "It seems to have a `<script>`, which won't run at its public link: published pages run no scripts on \
                           sloppod's own host, only on a publish host of its own (`SLOPPOD_PUBLISH_URL`).";

/// `propose_publish {shown}` and `show_user {path, publish: true}`: freezes the file and proposes publishing it.
pub async fn propose(
    state: &AppState,
    row: &db::SessionRow,
    shown: Uuid,
    trace_parent: Option<String>,
) -> Result<String, String> {
    let publications = Publications::of(state);
    let (snapshot, scripted) = publications
        .freeze(&crate::shown::Shown::of(state), row, shown)
        .await?;
    let live = records::live_of_shown(&state.db, shown)
        .await
        .map_err(internal)?;
    let scripts_off = scripted && !publications.scripts_on();
    let payload = json!({
        "shown": shown,
        "snapshot": snapshot.id,
        "name": snapshot.name,
        "content_type": snapshot.content_type,
        "size": snapshot.size,
        "update": live.is_some(),
        "scripts_off": scripts_off,
    });
    let proposal =
        crate::proposals::propose_prepared(state, row.id, KIND, payload, trace_parent).await?;
    Ok(proposed(proposal.id, live.is_some(), scripts_off))
}

/// What `propose` tells the agent of the proposal it made.
fn proposed(proposal: Uuid, update: bool, scripts_off: bool) -> String {
    let what = match update {
        true => "to publish it again at its public link",
        false => "to publish it at a public link",
    };
    let warning = match scripts_off {
        true => format!(" {SCRIPTS_OFF}"),
        false => String::new(),
    };
    format!(
        "Proposal {proposal} created {what}, waiting for the user. The file is frozen as it is now: approving it \
         publishes these bytes, not a later version, so change the file and propose again if it has to differ.{warning} \
         Check its status with get_proposal; once it's published, a notice gives you its link."
    )
}

/// The tool's definition, as the MCP server lists it.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Propose publishing a file you showed with `show_user` at a public link anyone can open without a sloppod login, for the user to share; `show_user {path, publish: true}` shows and proposes at once. The file is frozen now, and approving publishes exactly those bytes; a notice then gives you the link. Proposing a published file again updates what its link serves. Only when the user wants it shared: anyone with the link reads it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "shown": {"type": "string", "description": "The shown id, from `show_user`'s result"},
            },
            "required": ["shown"],
        },
    })
}

// The owner's API.

/// `GET /api/v1/publications`: the owner's publications, live ones first.
pub async fn list_api(
    State(state): State<AppState>,
    User(user): User,
) -> Result<Json<Vec<api::Publication>>, ApiError> {
    let base = base(&state.config);
    Ok(Json(
        records::list(&state.db, &user)
            .await?
            .iter()
            .map(|p| to_api(base, &state.credentials, p))
            .collect(),
    ))
}

/// `DELETE /api/v1/publications/{id}`: revokes it and deletes its snapshot.
pub async fn revoke_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    records::get(&state.db, &user, id)
        .await?
        .ok_or_else(|| ApiError::not_found("no such publication"))?;
    Publications::of(&state).revoke_by_owner(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
pub struct PublishBody {
    #[serde(default)]
    expires_at: Option<String>,
}

/// `POST /api/v1/sessions/{id}/shown/{shown}/publish`: the owner publishes a shown file as it is now, with no
/// proposal; again, it updates what its link serves.
pub async fn publish_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, shown)): Path<(Uuid, Uuid)>,
    body: Option<Json<PublishBody>>,
) -> Result<Json<api::Publication>, ApiError> {
    let row = db::owned_session(&state.db, id, &user)
        .await?
        .filter(|s| s.deleted_at.is_none())
        .ok_or_else(|| ApiError::not_found("no such session"))?;
    let expires_at = match body.and_then(|Json(b)| b.expires_at) {
        Some(at) => expiry(&Value::String(at)).map_err(|e| ApiError::invalid(e.0))?,
        None => None,
    };
    let publication = Publications::of(&state)
        .publish_now(&crate::shown::Shown::of(&state), &row, shown, expires_at)
        .await
        .map_err(ApiError::invalid)?;
    Ok(Json(to_api(
        base(&state.config),
        &state.credentials,
        &publication,
    )))
}

/// `GET /api/v1/publications/snapshots/{id}`: a snapshot, for its owner to review before it's published.
pub async fn snapshot_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let snapshot = records::snapshot(&state.db, id)
        .await?
        .filter(|s| s.owner == user)
        .ok_or_else(|| ApiError::not_found("no such snapshot"))?;
    let bytes = state
        .blobs
        .get(&BlobKey::published(id))
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("no such snapshot"))?;
    // On the UI's host, like the owner's other routes: never with scripts.
    let mut response = respond(&snapshot.name, &snapshot.content_type, bytes.into(), CSP);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// A published file's response: its type where a browser shows it, else an attachment, under `policy`.
fn respond(name: &str, content_type: &str, body: Body, policy: &'static str) -> Response {
    let (content_type, disposition) = match crate::shown::pane_type(content_type) {
        Some(ty) => (ty.to_owned(), "inline".to_owned()),
        None => (
            "application/octet-stream".to_owned(),
            crate::shown::attachment(name),
        ),
    };
    let mut response = body.into_response();
    let headers = response.headers_mut();
    let value = |v: &str| HeaderValue::from_str(v).unwrap_or(HeaderValue::from_static("invalid"));
    headers.insert(header::CONTENT_TYPE, value(&content_type));
    headers.insert(header::CONTENT_DISPOSITION, value(&disposition));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    response
}

// The public route.

/// The most client addresses a replica tracks at once (a few MB). While it tracks that many, a new address is refused
/// until the next prune makes room: only a flood from that many addresses in a window gets there.
const RATE_CLIENTS: usize = 100_000;

/// Requests each client address made in its current window.
struct Rates {
    clients: HashMap<String, (Instant, u32)>,
    pruned: Instant,
    capacity: usize,
}

impl Rates {
    fn new(capacity: usize, now: Instant) -> Self {
        Self {
            clients: HashMap::new(),
            pruned: now,
            capacity,
        }
    }

    /// Whether `client` may make another request at `now`. Addresses whose window has passed are forgotten once a
    /// window, so no request scans the map more often than that.
    fn allow(&mut self, client: &str, now: Instant) -> bool {
        if now.duration_since(self.pruned) >= RATE_WINDOW {
            self.clients
                .retain(|_, (start, _)| now.duration_since(*start) < RATE_WINDOW);
            self.pruned = now;
        }
        if self.clients.len() >= self.capacity && !self.clients.contains_key(client) {
            return false;
        }
        let entry = self.clients.entry(client.to_owned()).or_insert((now, 0));
        if now.duration_since(entry.0) >= RATE_WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= RATE
    }
}

static RATES: LazyLock<Mutex<Rates>> =
    LazyLock::new(|| Mutex::new(Rates::new(RATE_CLIENTS, Instant::now())));

/// Whether `client` may make another request now.
fn within_rate(client: &str) -> bool {
    RATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow(client, Instant::now())
}

/// The client's address: the last one the gateway added to `X-Forwarded-For`, else the connection's.
fn client(headers: &HeaderMap, peer: SocketAddr) -> String {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .rfind(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| peer.ip().to_string())
}

/// The public routes, `serve` at `/public/{token}/{name}`: anything else under `/public` gets the same `404`, never the
/// UI, which the deployer may route there without a login.
pub fn routes<S: Clone + Send + Sync + 'static>(serve: MethodRouter<S>) -> Router<S> {
    Router::new()
        .nest(
            PREFIX,
            Router::new()
                .route("/{token}/{name}", serve)
                .fallback(not_found),
        )
        // The nested router's fallback doesn't take the bare prefix with a trailing slash.
        .route(&format!("{PREFIX}/"), axum::routing::any(not_found))
}

async fn not_found() -> Response {
    not_found_response()
}

fn not_found_response() -> Response {
    let mut response = (StatusCode::NOT_FOUND, "not found").into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `GET` (and `HEAD`) `/public/{token}/{name}`, without a user: the snapshot a live publication serves. An unknown,
/// revoked, expired or misnamed link gets the same plain `404`.
pub async fn serve(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path((token, name)): Path<(String, String)>,
) -> Response {
    if !within_rate(&client(&headers, peer)) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response();
    }
    let host = request_host(&headers, &uri);
    Publications::of(&state)
        .serve(&token, &name, host.as_deref())
        .await
}

impl Publications {
    /// A public link's response to a request made on `host`: with the page's scripts on a publish host of its own,
    /// without them anywhere else, such as the UI's host, which may route the same path.
    pub async fn serve(&self, token: &str, name: &str, host: Option<&str>) -> Response {
        let publication = match records::by_token(&self.db, &token_hash(token)).await {
            Ok(Some(p)) if p.name == name => p,
            Ok(_) => return not_found_response(),
            Err(e) => {
                tracing::warn!(error = %e, "finding a publication");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        let bytes = match self
            .blobs
            .get(&BlobKey::published(publication.snapshot_id))
            .await
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return not_found_response(),
            Err(e) => {
                tracing::warn!(publication = %publication.id, error = %e, "reading a publication's snapshot");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        if let Err(e) = records::served(&self.db, publication.id).await {
            tracing::warn!(publication = %publication.id, error = %e, "noting a publication served");
        }
        let policy = match (&self.scripts_host, host) {
            (Some(scripts), Some(host)) if scripts == host => SCRIPTED_CSP,
            _ => CSP,
        };
        let mut response = respond(
            &publication.name,
            &publication.content_type,
            bytes.into(),
            policy,
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=300"),
        );
        response
    }
}

#[cfg(test)]
mod tests;
