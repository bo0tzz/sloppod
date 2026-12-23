//! Shown files published at public links (ADR 34, 2026-12-21), for people with no sloppod login.
//!
//! Each publication is the owner's decision on exactly the bytes that go out: the agent proposes one
//! (`propose_publish`, or `show_user {publish: true}`), which freezes the file as a snapshot in the blob store
//! (`published/<snapshot>`), and approving it publishes that snapshot, never a later read; serving makes an HTML
//! page's relative preview URLs absolute under its link (`unfurl`). The owner can also publish a shown file from its
//! card. Publishing the same file again moves its live link onto the new snapshot; revoking ends the link for good. The link is `/public/<token>/<name>`: the token is 32 random bytes, found by its SHA-256 and kept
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
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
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
use sloppod_db::publications::{self as records, Publication, Snapshot, SnapshotFile, Which};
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
/// A site's files' policy (ADR 34, 2026-12-22): as [`CSP`], or [`SCRIPTED_CSP`] with `scripts`, and images, styles,
/// fonts and media from `assets`, a CSP source for the publication's own URL prefix, and nowhere else on its host.
/// Without one it's the single file's policy.
pub fn site_policy(assets: Option<&str>, scripts: bool) -> String {
    match (assets, scripts) {
        (None, false) => CSP.to_owned(),
        (None, true) => SCRIPTED_CSP.to_owned(),
        (Some(a), false) => format!(
            "default-src 'none'; img-src {a} data:; style-src {a} 'unsafe-inline'; font-src {a}; media-src {a}; sandbox"
        ),
        (Some(a), true) => format!(
            "default-src 'none'; script-src 'unsafe-inline'; img-src {a} data:; style-src {a} 'unsafe-inline'; \
             font-src {a}; media-src {a}; webrtc 'block'; sandbox allow-scripts"
        ),
    }
}

/// The origin a request was made on, as a CSP source to put a path under: its `Host`, with its port, and `http`, which
/// matches `https` too. `None` when the host isn't a plain host name or address.
pub fn request_origin(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    origin_as("http", headers, uri)
}

/// The request's host and port as an origin with `scheme`, whose default port is the one left out.
fn origin_as(scheme: &str, headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let authority = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))?;
    let url = url::Url::parse(&format!("{scheme}://{authority}")).ok()?;
    if url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{scheme}://{host}{port}"))
}
/// Why a site's approval is refused without the count of files its review listed.
const SITE_REVIEW: &str = "a site is approved from a review that lists every one of its files; reload the proposal and approve it again";
/// Why the owner's own Publish refuses a live site.
const SITE_BY_PROPOSAL: &str =
    "a site is published again through a proposal, where each of its files is reviewed";
/// Publishing again at a link that ended since it was read, keeping its expiry: no link is made.
pub const LINK_ENDED: &str = "its link ended meanwhile, so it isn't published: publish it again to pick how long a new one lasts";
/// The most files a site has besides its entry page: a cold load of the whole site stays within one window's [`RATE`].
pub const SITE_FILES: usize = 99;
const _: () = assert!(SITE_FILES as u32 + 1 < RATE);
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

/// The scheme and host a request was made on, as the gateway passed them on (`X-Forwarded-Proto`, else `http`): where
/// a page's preview URLs point when links have no URL of their own.
pub fn request_root(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim);
    match scheme {
        Some(s) if s.eq_ignore_ascii_case("https") => origin_as("https", headers, uri),
        _ => request_origin(headers, uri),
    }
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

/// What a path segment of a link keeps as it is.
const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'~');

/// A publication's link, from its sealed token.
fn link(
    base: &str,
    credentials: &Credentials,
    publication: &Publication,
) -> anyhow::Result<String> {
    let token = credentials
        .vault()
        .decrypt_string(&publication.sealed_token)?;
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
        site: publication.site,
        files: publication.files.max(1) as u32,
        views_left: publication.views_left.map(|n| n.max(0) as u32),
        handler: publication.handler.clone(),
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
    let id = publication.id;
    let told = match (by, updated) {
        (By::Proposal, false) => {
            format!("sloppod: {name} is published at {link} (publication {id})")
        }
        (By::Proposal, true) => format!(
            "sloppod: {name} is published again: {link} (publication {id}) now serves the file as it was proposed"
        ),
        (By::Owner, false) => {
            format!("sloppod: the user published {name} at {link} (publication {id})")
        }
        (By::Owner, true) => format!(
            "sloppod: the user published {name} again: {link} (publication {id}) now serves the file as it is now"
        ),
    };
    // With no public URL configured, the link is a path on sloppod's own host, which means nothing pasted elsewhere.
    match link.starts_with('/') {
        true => format!(
            "{told}. That's a path on sloppod's own host, which sloppod doesn't know the address of: the user copies the \
             whole link from the file's card"
        ),
        false => told,
    }
}

/// What `publication`'s link ending tells its session's agent.
fn revoked_notice(publication: &Publication, expired: bool) -> String {
    let what = match expired {
        true => "expired",
        false => "was revoked",
    };
    format!(
        "sloppod: {}'s public link (publication {}) {what}; it serves nothing now, so don't offer it again",
        publication.name, publication.id
    )
}

/// What publishing sets a link's expiry to.
#[derive(Clone, Copy, Debug)]
pub enum Expiry {
    /// This time; none keeps a live link's expiry as it is then, and gives a new link none.
    At(Option<DateTime<Utc>>),
    /// Publishing again only at this publication, while it's live, keeping the expiry it has then.
    Keep(Uuid),
}

/// What a publication is for besides being the file's link: a view limit, and the app it's opened in.
#[derive(Clone, Copy, Debug, Default)]
pub struct Opening<'a> {
    pub views: Option<i32>,
    pub handler: Option<&'a str>,
}

/// Publications: their snapshots, links and revocations.
#[derive(Clone)]
pub struct Publications {
    db: PgPool,
    blobs: Arc<dyn BlobStore>,
    credentials: Arc<Credentials>,
    quota: u64,
    scripts_host: Option<String>,
    /// Where links point ([`base`]), when that's a URL of its own rather than the UI's origin.
    links: Option<String>,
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
            links: None,
            notices: None,
        }
    }

    /// Tells sessions' agents of their links (which start with [`Publications::with_links`]'s base) through `notices`.
    pub fn with_notices(mut self, notices: Arc<dyn Notices>) -> Self {
        self.notices = Some(notices);
        self
    }

    /// Runs published pages' scripts when they're requested on `host` ([`scripts_host`]).
    pub fn with_scripts_on(mut self, host: Option<String>) -> Self {
        self.scripts_host = host;
        self
    }

    /// Makes a page's preview URLs absolute under `base` ([`base`]); when it's empty, under the host each request is
    /// made on.
    pub fn with_links(mut self, base: &str) -> Self {
        self.links = (!base.is_empty()).then(|| base.to_owned());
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
        .with_links(base(&state.config))
        .with_notices(Arc::new(HubNotices(state.hub.clone())))
    }

    /// Tells the session's agent its file is published, and at which link.
    pub async fn tell_published(&self, publication: &Publication, updated: bool, by: By) {
        // A link made to open the file in an app is the owner's alone, gone within minutes: nothing for the agent.
        let Some(notices) = self
            .notices
            .as_ref()
            .filter(|_| publication.handler.is_none())
        else {
            return;
        };
        match link(
            self.links.as_deref().unwrap_or(""),
            &self.credentials,
            publication,
        ) {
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
        if let Some(notices) = self
            .notices
            .as_ref()
            .filter(|_| publication.handler.is_none())
        {
            let text = revoked_notice(publication, expired);
            notices.tell(publication.session_id, text).await;
        }
    }

    /// Whether published pages run their scripts at their links.
    pub fn scripts_on(&self) -> bool {
        self.scripts_host.is_some()
    }

    /// Freezes a session's shown file as a snapshot, within its owner's quota: with `site`, together with every other
    /// file under its directory (ADR 34, 2026-12-22). With whether any of its pages holds a `<script>`.
    pub async fn freeze(
        &self,
        shown: &crate::shown::Shown,
        session: &db::SessionRow,
        id: Uuid,
        site: bool,
    ) -> Result<(Snapshot, bool), String> {
        let (record, content_type, bytes) = shown.frozen(session.id, id).await?;
        let others = match site {
            true => {
                let room = crate::shown::MAX_COPY.saturating_sub(bytes.len() as u64);
                shown
                    .site_files(
                        session.id,
                        &record.path,
                        crate::link::work_dir(session),
                        SITE_FILES,
                        room,
                    )
                    .await?
            }
            false => Vec::new(),
        };
        let total = bytes.len() as u64 + others.iter().map(|(_, _, b)| b.len() as u64).sum::<u64>();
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
            content_type,
            size: total as i64,
            created_at: Utc::now(),
            site,
            files: 1 + others.len() as i32,
        };
        let files: Vec<SnapshotFile> = others
            .iter()
            .enumerate()
            .map(|(n, (path, content_type, bytes))| SnapshotFile {
                snapshot_id: snapshot.id,
                n: n as i32 + 1,
                path: path.clone(),
                content_type: content_type.clone(),
                size: bytes.len() as i64,
            })
            .collect();
        let scripted = has_script(&snapshot.content_type, &bytes)
            || others.iter().any(|(_, ty, bytes)| has_script(ty, bytes));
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
        let stored = async {
            records::add_snapshot_files(&self.db, &files)
                .await
                .map_err(anyhow::Error::from)?;
            self.blobs
                .put(&BlobKey::published(snapshot.id), bytes.to_vec())
                .await?;
            for (file, (_, _, bytes)) in files.iter().zip(&others) {
                self.blobs
                    .put(
                        &BlobKey::published_file(snapshot.id, file.n),
                        bytes.to_vec(),
                    )
                    .await?;
            }
            anyhow::Ok(())
        };
        if let Err(e) = stored.await {
            tracing::warn!(session = %session.id, error = %e, "storing a publication's snapshot");
            self.drop_snapshot(snapshot.id).await;
            return Err("sloppod couldn't store it; try again".into());
        }
        Ok((snapshot, scripted))
    }

    /// Publishes a snapshot: at its shown file's live link, or a new one, and tells the session's agent the link. Fails once the file is retracted, and, for
    /// the owner's own publishing (`direct`), while the link is a live site, checked under the same lock as the update.
    /// With [`Expiry::Keep`], only at that link while it's live, with the expiry it has then; [`LINK_ENDED`] otherwise.
    pub async fn publish(
        &self,
        snapshot: &Snapshot,
        expiry: Expiry,
        direct: bool,
    ) -> Result<(Publication, bool), String> {
        self.publish_as(snapshot, expiry, direct, Opening::default())
            .await
    }

    /// [`Self::publish`] with a view limit, or to open in an app: that's always a new link, apart from the file's.
    pub async fn publish_as(
        &self,
        snapshot: &Snapshot,
        expiry: Expiry,
        direct: bool,
        opening: Opening<'_>,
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
        let published = records::publish(
            &self.db,
            snapshot,
            records::New {
                id: Uuid::now_v7(),
                token_hash: &token_hash(&token),
                sealed_token: &sealed,
                expires_at: match expiry {
                    Expiry::At(at) => at,
                    Expiry::Keep(_) => None,
                },
                not_over_site: direct,
                keep: match expiry {
                    Expiry::At(_) => None,
                    Expiry::Keep(id) => Some(id),
                },
                views: opening.views,
                handler: opening.handler,
            },
        )
        .await
        .map_err(internal)?;
        let (publication, updated, ended) = match published {
            records::Published::Done(publication, updated, ended) => (*publication, updated, ended),
            records::Published::Gone => {
                return Err(
                    "the file was retracted, or its session archived or deleted, since, so it isn't published".into(),
                );
            }
            records::Published::Site => {
                self.drop_snapshot(snapshot.id).await;
                return Err(SITE_BY_PROPOSAL.into());
            }
            records::Published::Ended => {
                self.drop_snapshot(snapshot.id).await;
                return Err(LINK_ENDED.into());
            }
        };
        // Links past their expiry that the sweep hadn't revoked yet ended in the same transaction: the agent hears of
        // those here, since the sweep won't find them.
        for ended in &ended {
            self.tell_revoked(ended, true).await;
        }
        let by = match direct {
            true => By::Owner,
            false => By::Proposal,
        };
        // Told before the old snapshot's delete, so a revocation made meanwhile isn't told ahead of it.
        self.tell_published(&publication, updated, by).await;
        if let Some(previous) = previous.filter(|p| p.snapshot_id != snapshot.id && updated) {
            self.drop_snapshot(previous.snapshot_id).await;
        }
        Ok((publication, updated))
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
                parts.next(),
            ) {
                (Some(id), None, None) => keyed.push((id, entry.key)),
                // A site's other file.
                (Some(id), Some(n), None) if n.parse::<i32>().is_ok() => {
                    keyed.push((id, entry.key))
                }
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
    // A release before handler publications republishes every live row of a shown file, so during a rolling deploy or
    // after a rollback a file's link and an app's link can share a snapshot: revoking one leaves it to the other.
    match records::snapshot_served(db, id).await {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            tracing::warn!(snapshot = %id, error = %e, "checking whether a publication snapshot is served");
            return;
        }
    }
    let files = match records::snapshot_files(db, id).await {
        Ok(files) => files,
        Err(e) => {
            tracing::warn!(snapshot = %id, error = %e, "finding a publication snapshot's files");
            return;
        }
    };
    for file in files {
        if let Err(e) = blobs.delete(&BlobKey::published_file(id, file.n)).await {
            tracing::warn!(snapshot = %id, error = %e, "deleting a publication's file");
            return;
        }
    }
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
        let files = payload["files"].as_u64().unwrap_or(1);
        let name = match payload["site"].as_bool() == Some(true) {
            true => format!("the site at {name} ({files} files)"),
            false => name.to_owned(),
        };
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
        let files = match payload["snapshot"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
        {
            Some(id) => self
                .publications
                .files(id)
                .await
                .map_err(|e| Error::new(e.to_string()))?,
            None => Vec::new(),
        };
        Ok(json!({
            "snapshot": payload["snapshot"],
            "previous_snapshot": previous.as_ref().map(|p| p.snapshot_id),
            "previous_name": previous.as_ref().map(|p| p.name.clone()),
            "previous_site": previous.as_ref().is_some_and(|p| p.site),
            "files": files,
            "previous_content_type": previous.as_ref().map(|p| p.content_type.clone()),
        }))
    }

    fn edit(&self, payload: &Value, edits: &Value) -> sloppod_contracts::Result<Value> {
        // Refused before it's recorded as approved, so the owner can approve again from a review that lists them all;
        // `execute` checks it against the snapshot too.
        if payload["site"].as_bool() == Some(true)
            && edits["reviewed_files"].as_u64() != payload["files"].as_u64()
        {
            return Err(Error::new(SITE_REVIEW));
        }
        let Some(edits) = edits.as_object().filter(|e| !e.is_empty()) else {
            return Ok(payload.clone());
        };
        if edits
            .keys()
            .any(|k| k != "expires_at" && k != "reviewed_files")
        {
            return Err(Error::new(
                "only `expires_at` and `reviewed_files` can be set on publishing",
            ));
        }
        let mut payload = payload.clone();
        if let Some(at) = edits.get("expires_at") {
            expiry(at)?;
            payload["expires_at"] = at.clone();
        }
        // How many files the review listed, which a site's approval has to carry.
        if let Some(reviewed) = edits.get("reviewed_files") {
            if !reviewed.is_u64() {
                return Err(Error::new(
                    "`reviewed_files` is how many files the review listed",
                ));
            }
            payload["reviewed_files"] = reviewed.clone();
        }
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
        // A site goes out only from a review that listed all of its files: an approval from a UI that showed only its
        // entry page (one from before sites, during a rolling deploy) doesn't say how many it listed.
        if snapshot.site && payload["reviewed_files"].as_u64() != Some(snapshot.files as u64) {
            return Err(Error::new(SITE_REVIEW));
        }
        let expires_at = match &payload["expires_at"] {
            Value::String(at) => DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|t| t.with_timezone(&Utc)),
            _ => None,
        };
        let (publication, _) = self
            .publications
            .publish(&snapshot, Expiry::At(expires_at), false)
            .await
            .map_err(Error::new)?;
        // `publish` gave the agent the link in a notice of its own, so the proposal's result doesn't hold it too.
        let message = format!(
            "{} is published (publication {}); sloppod tells you its link in a notice of its own.",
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
    site: Option<bool>,
    trace_parent: Option<String>,
) -> Result<String, String> {
    let publications = Publications::of(state);
    let live = records::live_of_shown(&state.db, shown)
        .await
        .map_err(internal)?;
    let site = site.unwrap_or_else(|| live.as_ref().is_some_and(|p| p.site));
    let (snapshot, scripted) = publications
        .freeze(&crate::shown::Shown::of(state), row, shown, site)
        .await?;
    let scripts_off = scripted && !publications.scripts_on();
    let payload = json!({
        "shown": shown,
        "snapshot": snapshot.id,
        "name": snapshot.name,
        "content_type": snapshot.content_type,
        "size": snapshot.size,
        "site": snapshot.site,
        "files": snapshot.files,
        "update": live.is_some(),
        "scripts_off": scripts_off,
    });
    let proposal =
        crate::proposals::propose_prepared(state, row.id, KIND, payload, trace_parent).await?;
    let site_files = snapshot.site.then_some(snapshot.files);
    Ok(proposed(
        proposal.id,
        live.is_some(),
        site_files,
        scripts_off,
    ))
}

/// What `propose` tells the agent of the proposal it made: of a site, with how many files it has.
fn proposed(proposal: Uuid, update: bool, site_files: Option<i32>, scripts_off: bool) -> String {
    let what = match update {
        true => "to publish it again at its public link",
        false => "to publish it at a public link",
    };
    let what = match site_files {
        Some(files) => format!("{what}, as a site of {files} files"),
        None => what.to_owned(),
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
        "description": "Propose publishing a file you showed with `show_user` at a public link anyone can open without a sloppod login; `show_user {path, publish: true}` shows and proposes at once. The file is frozen now, and approving publishes exactly those bytes; a notice then gives you the link. Proposing a published file again updates what its link serves. `site: true` adds every file under its directory (no dotfiles), so its relative links work. Only when the user wants it shared: anyone with the link reads it. Before proposing an HTML page, give its head `<title>` and `<meta property=…>` tags so the link unfurls in chat apps: `og:title`, `og:description`, `og:type` (`website`), `og:image` as a relative path to a preview image (PNG or JPEG, about 1200×630) beside it, published with `site: true` so the image goes out with the page, and `<meta name=\"twitter:card\" content=\"summary_large_image\">`; the link makes the image's URL absolute when served.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "shown": {"type": "string", "description": "The shown id, from `show_user`'s result"},
                "site": {"type": "boolean", "description": "Left out: as published now"},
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
    /// A view limit: how many GETs the link answers with the file before it's revoked. Publishing again without one
    /// keeps the link's.
    #[serde(default)]
    views: Option<u32>,
}

/// The most views a link's limit can be set to; beyond that, it may as well have none.
pub const MAX_VIEWS: u32 = 10_000;

/// A view limit as the API takes it.
pub fn views(views: Option<u32>) -> Result<Option<i32>, ApiError> {
    match views {
        None => Ok(None),
        Some(n) if (1..=MAX_VIEWS).contains(&n) => Ok(Some(n as i32)),
        Some(_) => Err(ApiError::invalid(format!(
            "`views` is how many times the link is opened, 1 to {MAX_VIEWS}"
        ))),
    }
}

/// `POST /api/v1/sessions/{id}/shown/{shown}/publish`: the owner publishes a shown file as it is now, with no
/// proposal; again, it updates what its link serves. Never a site's: its files are reviewed in a proposal first.
pub async fn publish_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, shown)): Path<(Uuid, Uuid)>,
    body: Option<Json<PublishBody>>,
) -> Result<Json<api::Publication>, ApiError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let expires_at = match body.expires_at {
        Some(at) => expiry(&Value::String(at)).map_err(|e| ApiError::invalid(e.0))?,
        None => None,
    };
    let opening = Opening {
        views: views(body.views)?,
        handler: None,
    };
    publish_shown(&state, &user, id, shown, Expiry::At(expires_at), opening).await
}

#[derive(Debug, Default, Deserialize)]
pub struct RepublishBody {
    /// A new view limit; left out, the link keeps its own.
    #[serde(default)]
    views: Option<u32>,
}

/// `POST /api/v1/sessions/{id}/shown/{shown}/publish/{publication}`: the same, again only at that link while it's the
/// file's live one, with the expiry it has then, and its view limit unless `views` sets one; 409 [`LINK_ENDED`] once
/// it isn't. A route of its own, so a release without it refuses it rather than publishing at a new link.
pub async fn republish_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, shown, publication)): Path<(Uuid, Uuid, Uuid)>,
    body: Option<Json<RepublishBody>>,
) -> Result<Json<api::Publication>, ApiError> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let opening = Opening {
        views: views(body.views)?,
        handler: None,
    };
    publish_shown(&state, &user, id, shown, Expiry::Keep(publication), opening).await
}

pub(crate) async fn publish_shown(
    state: &AppState,
    user: &str,
    id: Uuid,
    shown: Uuid,
    expiry_of: Expiry,
    opening: Opening<'_>,
) -> Result<Json<api::Publication>, ApiError> {
    let row = db::owned_session(&state.db, id, user)
        .await?
        .filter(|s| s.deleted_at.is_none())
        .ok_or_else(|| ApiError::not_found("no such session"))?;
    // Opening it in an app leaves the file's link as it is, whatever that is.
    if opening.handler.is_none() {
        let live = records::live_of_shown(&state.db, shown)
            .await?
            .filter(|p| p.expires_at.is_none_or(|at| at > chrono::Utc::now()));
        // Checked again as it publishes; here so an ended link doesn't cost a snapshot.
        if let Expiry::Keep(id) = expiry_of
            && live.as_ref().is_none_or(|p| p.id != id)
        {
            return Err(ApiError::conflict(LINK_ENDED));
        }
        if live.as_ref().is_some_and(|p| p.site) {
            return Err(ApiError::invalid(SITE_BY_PROPOSAL));
        }
    }
    let publications = Publications::of(state);
    let (snapshot, _) = publications
        .freeze(&crate::shown::Shown::of(state), &row, shown, false)
        .await
        .map_err(ApiError::invalid)?;
    let (publication, _) = publications
        .publish_as(&snapshot, expiry_of, true, opening)
        .await
        .map_err(|e| match e == LINK_ENDED {
            true => ApiError::conflict(e),
            false => ApiError::invalid(e),
        })?;
    Ok(Json(to_api(
        base(&state.config),
        &state.credentials,
        &publication,
    )))
}

/// `GET /api/v1/publications/snapshots/{id}`: a snapshot's entry page, for its owner to review before it's published,
/// under [`CSP`] whatever it is: a site's other files are reviewed on the session's files host ([`review_file`]).
pub async fn snapshot_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let snapshot = records::snapshot(&state.db, id)
        .await?
        .filter(|s| s.owner == user)
        .ok_or_else(|| ApiError::not_found("no such snapshot"))?;
    let (name, content_type, bytes) = snapshot_file(
        &state.db,
        state.blobs.as_ref(),
        &Served::of_snapshot(&snapshot),
        &snapshot.name,
    )
    .await
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::not_found("no such snapshot"))?;
    // On the UI's host, like the owner's other routes: never with scripts.
    let mut response = respond(&name, &content_type, bytes.into(), CSP);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /api/v1/publications/snapshots/{id}/files/{*path}`: one of a snapshot's files, for its owner to download
/// before it's published, always as an attachment: each file can be inspected, whether or not it renders in a frame.
pub async fn snapshot_download_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, path)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    let snapshot = records::snapshot(&state.db, id)
        .await?
        .filter(|s| s.owner == user)
        .ok_or_else(|| ApiError::not_found("no such snapshot"))?;
    let (name, _, bytes) = snapshot_file(
        &state.db,
        state.blobs.as_ref(),
        &Served::of_snapshot(&snapshot),
        &path,
    )
    .await
    .map_err(ApiError::internal)?
    .ok_or_else(|| ApiError::not_found("no such file"))?;
    let mut response = respond(&name, "application/octet-stream", bytes.into(), CSP);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// Where a session's snapshots are reviewed on its files host (ADR 34, 2026-12-22): `/published/<snapshot>/<path>`.
pub const REVIEW_PREFIX: &str = "/published/";

/// The policy a site's file is reviewed with on the files host: images, styles, fonts and media from `assets`, a CSP
/// source for the reviewed snapshot's own URL prefix, so nothing else the files host serves shows in its review, and
/// nothing that runs or sends. It's framed same-origin with the files host, which holds no credential of the UI's.
pub fn review_policy(ui_origin: &str, assets: Option<&str>) -> String {
    let assets = assets.unwrap_or("'none'");
    format!(
        "default-src 'none'; img-src {assets} data:; style-src {assets} 'unsafe-inline'; font-src {assets}; \
         media-src {assets}; form-action 'none'; base-uri 'none'; frame-ancestors {ui_origin}"
    )
}

/// `GET /published/<snapshot>/<path>` on a session's files host: a file of one of that session's snapshots, for the
/// owner whose login it is, under [`review_policy`], made on `origin` ([`request_origin`]). `None` for a path it doesn't name, or a snapshot that isn't the
/// login's session's and owner's.
pub async fn review_file(
    db: &PgPool,
    blobs: &dyn BlobStore,
    owner: &str,
    session: Uuid,
    ui_origin: &str,
    origin: Option<&str>,
    rest: &str,
) -> anyhow::Result<Option<Response>> {
    let Some((id, path)) = rest.split_once('/') else {
        return Ok(None);
    };
    let Ok(id) = id.parse::<Uuid>() else {
        return Ok(None);
    };
    let Some(snapshot) = records::snapshot(db, id)
        .await?
        .filter(|s| s.owner == owner && s.session_id == session)
    else {
        return Ok(None);
    };
    let path = percent_encoding::percent_decode_str(path).decode_utf8()?;
    let Some((name, content_type, bytes)) =
        snapshot_file(db, blobs, &Served::of_snapshot(&snapshot), &path).await?
    else {
        return Ok(None);
    };
    let mut response = respond(
        &name,
        &content_type,
        bytes.into(),
        &review_policy(
            ui_origin,
            origin
                .map(|o| format!("{o}{REVIEW_PREFIX}{id}/"))
                .as_deref(),
        ),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(Some(response))
}

/// What a snapshot's files are found by.
struct Served<'a> {
    snapshot: Uuid,
    name: &'a str,
    content_type: &'a str,
    site: bool,
}

impl<'a> Served<'a> {
    fn of_snapshot(snapshot: &'a Snapshot) -> Self {
        Self {
            snapshot: snapshot.id,
            name: &snapshot.name,
            content_type: &snapshot.content_type,
            site: snapshot.site,
        }
    }
}

/// One of a snapshot's files, as its review lists them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SiteFile {
    pub path: String,
    pub content_type: String,
    pub size: u64,
}

impl Publications {
    /// A snapshot's files, its entry page first, then a site's others by path.
    pub async fn files(&self, id: Uuid) -> sqlx::Result<Vec<SiteFile>> {
        let Some(snapshot) = records::snapshot(&self.db, id).await? else {
            return Ok(Vec::new());
        };
        let others = records::snapshot_files(&self.db, id).await?;
        let rest: i64 = others.iter().map(|f| f.size).sum();
        let mut files = vec![SiteFile {
            path: snapshot.name,
            content_type: snapshot.content_type,
            size: (snapshot.size - rest).max(0) as u64,
        }];
        files.extend(others.into_iter().map(|f| SiteFile {
            path: f.path,
            content_type: f.content_type,
            size: f.size as u64,
        }));
        Ok(files)
    }
}

/// The file at `path` in a snapshot: its entry page by its name, else one of a site's other files, matched exactly
/// against the paths recorded; for a site, an empty path, or one ending in `/`, is the `index.html` there. Its name, type and
/// bytes, or `None` when it has no such file.
async fn snapshot_file(
    db: &PgPool,
    blobs: &dyn BlobStore,
    served: &Served<'_>,
    path: &str,
) -> anyhow::Result<Option<(String, String, Vec<u8>)>> {
    let path = match served.site && (path.is_empty() || path.ends_with('/')) {
        true => format!("{path}index.html"),
        false => path.to_owned(),
    };
    let (key, content_type) = if path == served.name {
        (
            BlobKey::published(served.snapshot),
            served.content_type.to_owned(),
        )
    } else if served.site {
        match records::snapshot_file(db, served.snapshot, &path).await? {
            Some(file) => (
                BlobKey::published_file(served.snapshot, file.n),
                file.content_type,
            ),
            None => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
    Ok(blobs
        .get(&key)
        .await?
        .map(|bytes| (name, content_type, bytes.to_vec())))
}

/// A published file's response: its type where a browser shows it or a page loads it (a font), else an attachment,
/// under `csp`.
fn respond(name: &str, content_type: &str, body: Body, csp: &str) -> Response {
    let (content_type, disposition) = match crate::shown::pane_type(content_type) {
        Some(ty) => (ty.to_owned(), "inline".to_owned()),
        None if content_type.starts_with("font/") => {
            (content_type.to_owned(), crate::shown::attachment(name))
        }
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
    headers.insert(header::CONTENT_SECURITY_POLICY, value(csp));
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

/// The public routes, `serve` at `/public/{token}/{*path}` and `/public/{token}/`: anything else under `/public` gets
/// the same `404`, never the UI, which the deployer may route there without a login.
pub fn routes<S: Clone + Send + Sync + 'static>(serve: MethodRouter<S>) -> Router<S> {
    Router::new()
        .nest(
            PREFIX,
            Router::new()
                .route("/{token}/", serve.clone())
                .route("/{token}/{*path}", serve)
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

/// `GET` (and `HEAD`) `/public/{token}/{*path}`, without a user: the file at `path` of the snapshot a live publication
/// serves; `/public/{token}/` is a site's `index.html`. An unknown, revoked or expired link, or a path the snapshot
/// doesn't have, gets the same plain `404`.
pub async fn serve(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    Path(params): Path<HashMap<String, String>>,
) -> Response {
    let mut response = if !within_rate(&client(&headers, peer)) {
        (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response()
    } else if let Some(token) = params.get("token") {
        let host = request_host(&headers, &uri);
        Publications::of(&state)
            .serve(
                token,
                params.get("path").map_or("", String::as_str),
                host.as_deref(),
                request_origin(&headers, &uri).as_deref(),
                request_root(&headers, &uri).as_deref(),
                method == Method::HEAD,
            )
            .await
    } else {
        not_found_response()
    };
    // A web app fetching an ended link sees its status, rather than a CORS failure it can't tell from the network's.
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

impl Publications {
    /// A public link's response to a request made on `host`, at `origin` ([`request_origin`]): with the page's scripts on
    /// a publish host of its own, without them anywhere else, such as the UI's host, which may route the same path. An
    /// HTML page's relative preview URLs are made absolute under its link, on the links' own URL or else on `root`
    /// ([`request_root`]).
    /// A public link's response to a request made on `host`, at `origin` ([`request_origin`]): with the page's scripts on
    /// a publish host of its own, without them anywhere else, such as the UI's host, which may route the same path. An
    /// HTML page's relative preview URLs are made absolute under its link, on the links' own URL or else on `root`
    /// ([`request_root`]). A `GET` answered with a file uses up one of a view limit's views (a `HEAD` doesn't), and the
    /// last one revokes the link.
    pub async fn serve(
        &self,
        token: &str,
        path: &str,
        host: Option<&str>,
        origin: Option<&str>,
        root: Option<&str>,
        head: bool,
    ) -> Response {
        // A limited link's view is taken only of the snapshot read: publishing again meanwhile reads the new one.
        let mut attempts = 0;
        let (publication, name, content_type, bytes) = loop {
            attempts += 1;
            let publication = match records::by_token(&self.db, &token_hash(token)).await {
                Ok(Some(p)) => p,
                Ok(None) => return not_found_response(),
                Err(e) => {
                    tracing::warn!(error = %e, "finding a publication");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            };
            let served = Served {
                snapshot: publication.snapshot_id,
                name: &publication.name,
                content_type: &publication.content_type,
                site: publication.site,
            };
            let (name, content_type, bytes) = match snapshot_file(
                &self.db,
                self.blobs.as_ref(),
                &served,
                path,
            )
            .await
            {
                Ok(Some(file)) => file,
                Ok(None) => return not_found_response(),
                Err(e) => {
                    tracing::warn!(publication = %publication.id, error = %e, "reading a publication's snapshot");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            };
            if publication.views_left.is_none() || head {
                break (publication, name, content_type, bytes);
            }
            match records::take_view(&self.db, publication.id, publication.snapshot_id).await {
                // Revoked as its last view was taken; the bytes are read, so its snapshot can go. If this replica stops
                // first, the sweep deletes it, as it does every snapshot nothing serves.
                Ok(records::View::Last(snapshot)) => {
                    self.drop_snapshot(snapshot).await;
                    self.tell_revoked(&publication, false).await;
                    break (publication, name, content_type, bytes);
                }
                Ok(records::View::Taken) => break (publication, name, content_type, bytes),
                // Another request took the last view, or the link was published again or ended meanwhile: read it again.
                Ok(records::View::None) if attempts < 3 => continue,
                Ok(records::View::None) => return not_found_response(),
                Err(e) => {
                    tracing::warn!(publication = %publication.id, error = %e, "counting a publication's view");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            }
        };
        let limited = publication.views_left.is_some();
        if let Err(e) = records::served(&self.db, publication.id).await {
            tracing::warn!(publication = %publication.id, error = %e, "noting a publication served");
        }
        let scripts =
            matches!((&self.scripts_host, host), (Some(scripts), Some(host)) if scripts == host);
        // A site's assets are its link's own, never anything else on the host, which may be the UI's.
        let assets = origin
            .filter(|_| publication.site)
            .filter(|_| {
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .map(|origin| format!("{origin}{PREFIX}/{token}/"));
        let policy = site_policy(assets.as_deref(), scripts);
        let bytes = match content_type.as_str() {
            "text/html" => self
                .page_url(root, token, path)
                .and_then(|(page, link)| unfurl::absolute(&bytes, &page, &link))
                .unwrap_or(bytes),
            _ => bytes,
        };
        let mut response = respond(&name, &content_type, bytes.into(), &policy);
        // A limited link's views are counted here, so a cache in between mustn't answer for it.
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(match limited {
                true => "no-store",
                false => "private, max-age=300",
            }),
        );
        // The link is public, and no credential goes with a request for it, so any page may read it: a web app that
        // opens files from a URL, and a sandboxed page's fonts, which load in CORS mode from its opaque origin.
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        response
    }

    /// The absolute URL a page was requested at, `/public/<token>/<path>` on the links' URL, else on `root`, and its
    /// publication's link, `/public/<token>/`, as URLs serialize it.
    fn page_url(&self, root: Option<&str>, token: &str, path: &str) -> Option<(url::Url, String)> {
        let base = self.links.as_deref().or(root)?.trim_end_matches('/');
        let path = path
            .split('/')
            .map(|s| percent_encoding::utf8_percent_encode(s, SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/");
        let token = percent_encoding::utf8_percent_encode(token, SEGMENT);
        let link = url::Url::parse(&format!("{base}{PREFIX}/{token}/")).ok()?;
        let url = link.join(&path).ok()?;
        matches!(url.scheme(), "http" | "https").then(|| (url, link.to_string()))
    }
}

pub mod handlers;
mod unfurl;

#[cfg(test)]
mod tests;
