//! Files and ports a session shows the user (ADR 34): `show_user` records one, `retract_shown` takes it back, and the
//! API serves a file to the owner, inline for a raster image and as a download for any kind; the preview origin's
//! files host serves it in the pane (`previews`). A port is only recorded, for the UI to open on the preview domain.
//!
//! Reads are live but cached: each one goes to the session's pod while it's up (saying what copy the runtime has, so
//! an unchanged file comes back as only that), and keeps the latest copy, up to [`MAX_COPY`], in the blob store. While
//! the pod is parked, stopped or unreachable, the copy is served, as of when it was read. A missing object means no
//! copy is kept, whatever removed it.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde::Deserialize;
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_contracts::workspace_path;
use sloppod_db::shown::{self as records, ShownFile};
use sloppod_protocol::api;
use sloppod_protocol::link::{FileStamp, Listing};
use sloppod_session::agent::StreamRefused;
use sloppod_state::streams::DialbackError;
use sqlx::PgPool;
use uuid::Uuid;

use crate::api::ApiError;
use crate::streams::{FileRead, StreamError};
use crate::users::User;
use crate::{AppState, db};

/// The largest file a copy is kept of: a larger one is served only live.
pub const MAX_COPY: u64 = 25 * 1024 * 1024;
/// The most a session keeps of copies: past it, the ones opened least recently go.
pub const SESSION_COPIES: u64 = 100 * 1024 * 1024;
/// The policy every shown file is served with: nothing in it runs or loads anything.
pub const CSP: &str = "default-src 'none'; sandbox";

/// The raster images the inline route serves, by their magic bytes.
const RASTER: [(&str, &[u8]); 4] = [
    ("image/png", b"\x89PNG\r\n\x1a\n"),
    ("image/jpeg", b"\xff\xd8\xff"),
    ("image/gif", b"GIF8"),
    ("image/webp", b"RIFF"),
];

/// Whether a shown file's type renders inline in the chat.
pub fn inline(content_type: &str) -> bool {
    RASTER.iter().any(|(ty, _)| *ty == content_type)
}

/// A file's type: a raster image by its magic bytes, anything else by its name's extension.
pub fn content_type(path: &str, head: &[u8]) -> String {
    for (ty, magic) in RASTER {
        let webp = ty != "image/webp" || head.get(8..12) == Some(b"WEBP");
        if head.starts_with(magic) && webp {
            return ty.to_owned();
        }
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "svg" => "image/svg+xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "csv" => "text/csv",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" | "yaml" | "yml" | "toml" | "xml" | "rs" | "ts" | "js" | "py" | "go"
        | "sh" | "diff" | "patch" => "text/plain; charset=utf-8",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        _ => "application/octet-stream",
    }
    .to_owned()
}

/// Why a file couldn't be read from the pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// The pod is parked, stopped, starting or not linked: a copy may stand in.
    Down(String),
    /// The pod said why it couldn't (it doesn't exist, it's a directory, it leads outside the workspace).
    Failed(String),
}

/// A file as the pod has it.
pub enum Live {
    Unchanged,
    Changed {
        stamp: FileStamp,
        bytes: BoxStream<'static, Result<Bytes, String>>,
    },
}

/// What showing files needs of session pods: a file's bytes, or word that it's unchanged.
#[async_trait]
pub trait Pods: Send + Sync + 'static {
    /// Reads `path`, relative to the workspace root, unless it still matches `unless`.
    async fn read(
        &self,
        session: Uuid,
        path: &str,
        unless: Option<FileStamp>,
    ) -> Result<Live, Unread>;

    /// Whether something listens on `port` in the session's pod: a stream to it opens. Why not, in words for the agent.
    async fn listens(&self, session: Uuid, port: u16) -> Result<(), String>;

    /// Lists `path`, a directory relative to the workspace root (ADR 34, 2026-12-22).
    async fn list(&self, _session: Uuid, _path: &str) -> Result<Listing, Unread> {
        Err(Unread::Failed(
            "listing a directory isn't supported here".into(),
        ))
    }
}

/// The runtime's own pods, through their supervisors' streams.
pub struct LivePods(pub AppState);

#[async_trait]
impl Pods for LivePods {
    async fn read(
        &self,
        session: Uuid,
        path: &str,
        unless: Option<FileStamp>,
    ) -> Result<Live, Unread> {
        match crate::streams::read_file(&self.0, session, path, unless).await {
            Ok(FileRead::Unchanged) => Ok(Live::Unchanged),
            Ok(FileRead::Changed { stamp, bytes }) => Ok(Live::Changed {
                stamp,
                bytes: bytes.map(|b| b.map_err(|e| e.to_string())).boxed(),
            }),
            Err(StreamError::Dialback(DialbackError::Failed(why))) => Err(Unread::Failed(why)),
            Err(StreamError::Path(e)) => Err(Unread::Failed(e.to_string())),
            Err(
                e @ (StreamError::Refused(
                    StreamRefused::Unlinked | StreamRefused::Starting | StreamRefused::TooOld,
                )
                | StreamError::Dialback(DialbackError::TimedOut)
                | StreamError::Broken(_)),
            ) => Err(Unread::Down(e.to_string())),
        }
    }

    async fn listens(&self, session: Uuid, port: u16) -> Result<(), String> {
        match crate::streams::open_port(&self.0, session, port).await {
            Ok(_) => Ok(()),
            Err(StreamError::Dialback(DialbackError::Failed(why))) => Err(format!(
                "nothing is listening on port {port} in this session ({why}); start the server, then show it again"
            )),
            Err(e) => Err(format!("couldn't reach port {port}: {e}")),
        }
    }

    async fn list(&self, session: Uuid, path: &str) -> Result<Listing, Unread> {
        crate::streams::list_dir(&self.0, session, path)
            .await
            .map_err(|e| match e {
                StreamError::Dialback(DialbackError::Failed(why)) => Unread::Failed(why),
                StreamError::Path(e) => Unread::Failed(e.to_string()),
                StreamError::Refused(StreamRefused::TooOld) => Unread::Failed(
                    "the session's pod is too old to list a directory; it can once it's restarted"
                        .into(),
                ),
                e => Unread::Down(e.to_string()),
            })
    }
}

/// Shown files: their records, their copies, and the pods they're read from.
#[derive(Clone)]
pub struct Shown {
    db: PgPool,
    blobs: Arc<dyn BlobStore>,
    pods: Arc<dyn Pods>,
    limits: Limits,
    /// Whether the deployment has a preview domain: without one, a port can't be shown.
    previews: bool,
}

/// How large a file a copy is kept of, and how much a session keeps of copies.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub copy: u64,
    pub session: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            copy: MAX_COPY,
            session: SESSION_COPIES,
        }
    }
}

/// What a read came to.
enum Fresh {
    /// Read whole (at most [`MAX_COPY`]), and its copy written.
    Whole { read: records::Read, bytes: Bytes },
    /// Unchanged since its copy, which is these bytes.
    Unchanged(Bytes),
    /// Too large to keep: its first bytes, then the rest, live.
    Large {
        read: records::Read,
        head: Bytes,
        rest: BoxStream<'static, Result<Bytes, String>>,
    },
}

/// A shown file ready to serve.
pub struct Served {
    pub record: ShownFile,
    pub content_type: String,
    /// When the copy served was read, when it's a copy rather than live.
    pub copy_of: Option<chrono::DateTime<chrono::Utc>>,
    pub body: Body,
}

/// How a shown file is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Serve {
    /// In the chat: only a raster image.
    Inline,
    /// As a download: any kind.
    Download,
    /// On the files host, in the pane or a tab: any kind, with its type where a browser shows it.
    Pane,
}

impl Shown {
    pub fn new(db: PgPool, blobs: Arc<dyn BlobStore>, pods: Arc<dyn Pods>) -> Self {
        Self {
            db,
            blobs,
            pods,
            limits: Limits::default(),
            previews: false,
        }
    }

    #[cfg(test)]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// With previews on (a preview domain) or off, which decides whether a port can be shown.
    pub fn with_previews(mut self, on: bool) -> Self {
        self.previews = on;
        self
    }

    /// The runtime's: its database and blob store, and the sessions' pods.
    pub fn of(state: &AppState) -> Self {
        Self::new(
            state.db.clone(),
            state.blobs.clone(),
            Arc::new(LivePods(state.clone())),
        )
        .with_previews(state.config.preview_domain.is_some())
    }

    /// `show_user {port, title?}`: checks that something listens there, and records it (or the record it has).
    pub async fn show_port(
        &self,
        session: Uuid,
        port: u16,
        title: Option<&str>,
    ) -> Result<String, String> {
        if !self.previews {
            return Err("previews are off in this deployment (it has no preview domain), so a port can't be shown; show a file instead, such as a screenshot".into());
        }
        if port == 0 {
            return Err("`port` is 1 to 65535".into());
        }
        self.pods.listens(session, port).await?;
        let record = records::show_port(&self.db, session, port, title)
            .await
            .map_err(internal)?;
        Ok(format!(
            "Shown (shown {}). It's a card in the chat, and in the session's header, that opens port {port} beside the chat; nothing waits on it.",
            record.id
        ))
    }

    /// `show_user {path, title?}`: reads the file now, and records it (or the record the path has), answering the agent.
    pub async fn show(
        &self,
        session: &db::SessionRow,
        path: &str,
        title: Option<&str>,
    ) -> Result<String, String> {
        Ok(self.show_file(session, path, title).await?.1)
    }

    /// [`Self::show`], with the record's id.
    pub async fn show_file(
        &self,
        session: &db::SessionRow,
        path: &str,
        title: Option<&str>,
    ) -> Result<(Uuid, String), String> {
        let path = crate::streams::named_file(session, path).map_err(|e| e.to_string())?;
        let existing = records::current(&self.db, session.id, &path)
            .await
            .map_err(internal)?;
        let id = existing.as_ref().map_or_else(Uuid::new_v4, |r| r.id);
        let fresh = match self.refresh(session.id, id, &path, existing.as_ref()).await {
            Ok(fresh) => fresh,
            Err(Unread::Failed(why)) => return Err(why),
            Err(Unread::Down(why)) => return Err(format!("couldn't read it: {why}")),
        };
        let read = match &fresh {
            Fresh::Whole { read, .. } | Fresh::Large { read, .. } => read.clone(),
            Fresh::Unchanged(bytes) => {
                let record = existing.as_ref().expect("unchanged only from a record");
                records::Read {
                    size: bytes.len() as i64,
                    mtime: record.mtime,
                    content_type: record.content_type.clone(),
                    kept: true,
                }
            }
        };
        let record = records::shown(&self.db, session.id, id, &path, title, &read)
            .await
            .map_err(internal)?;
        if record.id != id {
            // Shown at the same moment by another call, which made the record: this copy is under the wrong id.
            self.drop_copy(session.id, id).await;
        }
        self.trim(session.id).await;
        let mut answer = format!("Shown (shown {}).", record.id);
        if read.size as u64 > self.limits.copy {
            answer.push_str(
                " It's over 25 MB, so no copy is kept: the user can open or download it only while this session runs.",
            );
        } else {
            answer.push_str(
                " It's a card in the chat that the user can open or download; nothing waits on it.",
            );
        }
        Ok((record.id, answer))
    }

    /// `retract_shown {id, reason}`: only one of the session's own records.
    pub async fn retract(&self, session: Uuid, id: Uuid, reason: &str) -> Result<String, String> {
        if let Some(newly) = records::retract_port(&self.db, session, id, reason)
            .await
            .map_err(internal)?
        {
            if !newly {
                return Err("it's retracted already".into());
            }
            return Ok("Retracted: its card stays in the chat, muted, with your reason, and the port leaves the session's header; the user can't open it from sloppod any more. Showing the port again makes a new card.".into());
        }
        let newly = records::retract(&self.db, session, id, reason)
            .await
            .map_err(internal)?
            .ok_or("no such shown item of yours")?;
        self.drop_copy(session, id).await;
        let revoked = crate::publications::revoke(
            &self.db,
            self.blobs.as_ref(),
            sloppod_db::publications::Which::OfShown(id),
        )
        .await
        .map_err(internal)?;
        if !newly {
            return Err("it's retracted already".into());
        }
        let link = match revoked.is_empty() {
            true => "",
            false => " Its public link is revoked too.",
        };
        Ok(format!(
            "Retracted: its card stays in the chat, muted, with your reason, and the file can't be opened from it.{link} Showing the path again makes a new card."
        ))
    }

    /// The owner's list of a session's shown files alone, for the tests of files.
    #[cfg(test)]
    pub async fn list(&self, owner: &str, session: Uuid) -> Result<Vec<api::ShownFile>, ApiError> {
        owned(&self.db, owner, session).await?;
        Ok(records::list(&self.db, session)
            .await?
            .iter()
            .map(to_api)
            .collect())
    }

    /// The owner's list of everything a session showed, files and ports, oldest first.
    pub async fn list_all(&self, owner: &str, session: Uuid) -> Result<Vec<api::Shown>, ApiError> {
        owned(&self.db, owner, session).await?;
        let files = records::list(&self.db, session).await?;
        let ports = records::list_ports(&self.db, session).await?;
        let mut all: Vec<(chrono::DateTime<chrono::Utc>, api::Shown)> = files
            .iter()
            .map(|f| (f.created_at, api::Shown::File(to_api(f))))
            .chain(
                ports
                    .iter()
                    .map(|p| (p.created_at, api::Shown::Port(port_to_api(p)))),
            )
            .collect();
        all.sort_by_key(|(at, _)| *at);
        Ok(all.into_iter().map(|(_, shown)| shown).collect())
    }
    /// A shown file for its session's owner: read live while the pod is up, from its copy while it's down.
    pub async fn open(
        &self,
        owner: &str,
        session: Uuid,
        id: Uuid,
        serve: Serve,
    ) -> Result<Served, ApiError> {
        owned(&self.db, owner, session).await?;
        let record = records::get(&self.db, session, id)
            .await?
            .ok_or_else(|| ApiError::not_found("no such shown file"))?;
        if record.retracted_at.is_some() {
            return Err(retracted(&record));
        }
        let served = match self.refresh(session, id, &record.path, Some(&record)).await {
            Ok(fresh) => {
                let (read, content_type, body) = match fresh {
                    Fresh::Whole { read, bytes } => {
                        let ty = read.content_type.clone();
                        (Some(read), ty, Body::from(bytes))
                    }
                    Fresh::Unchanged(bytes) => {
                        (None, record.content_type.clone(), Body::from(bytes))
                    }
                    Fresh::Large { read, head, rest } => {
                        let ty = read.content_type.clone();
                        let body = futures::stream::once(async { Ok(head) })
                            .chain(rest)
                            .map(|chunk| chunk.map_err(std::io::Error::other));
                        (Some(read), ty, Body::from_stream(body))
                    }
                };
                if !records::read(&self.db, id, read.as_ref()).await? {
                    // Retracted while it was read: the copy just written goes too.
                    self.drop_copy(session, id).await;
                    return Err(retracted(&record));
                }
                if read.is_some() {
                    self.trim(session).await;
                }
                Served {
                    record,
                    content_type,
                    copy_of: None,
                    body,
                }
            }
            Err(unread) => {
                let gone_live = match &unread {
                    Unread::Down(_) => "it can be opened only while its session runs".to_owned(),
                    Unread::Failed(why) => why.clone(),
                };
                let copy = match record.kept {
                    true => self.copy(session, id).await,
                    false => None,
                };
                let Some(bytes) = copy else {
                    return Err(match unread {
                        Unread::Down(_) => {
                            ApiError::unavailable(format!("no copy of it is kept, so {gone_live}"))
                        }
                        Unread::Failed(why) => ApiError::not_found(why),
                    });
                };
                records::opened(&self.db, id, matches!(unread, Unread::Failed(_))).await?;
                Served {
                    content_type: record.content_type.clone(),
                    copy_of: Some(record.read_at),
                    record,
                    body: Body::from(bytes),
                }
            }
        };
        if serve == Serve::Inline && !inline(&served.content_type) {
            return Err(ApiError::new(
                sloppod_base::api_error::ErrorKind::UnsupportedType,
                format!(
                    "only PNG, JPEG, GIF and WebP images show inline; this is {}: download it",
                    served.content_type
                ),
            ));
        }
        Ok(served)
    }

    /// A session's shown file whole, to publish (ADR 34, 2026-12-21): read live while the pod is up, its copy while
    /// it's down; never one over [`MAX_COPY`]. The record, its type and its bytes.
    pub async fn frozen(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> Result<(ShownFile, String, Bytes), String> {
        let record = records::get(&self.db, session, id)
            .await
            .map_err(internal)?
            .ok_or("no such shown file in this session; a port can't be published")?;
        if record.retracted_at.is_some() {
            return Err("it's retracted".into());
        }
        let too_large = || {
            format!(
                "it's over {} MB, larger than a published file may be",
                self.limits.copy / (1024 * 1024)
            )
        };
        match self.refresh(session, id, &record.path, Some(&record)).await {
            Ok(Fresh::Whole { read, bytes }) => {
                if !records::read(&self.db, id, Some(&read))
                    .await
                    .map_err(internal)?
                {
                    self.drop_copy(session, id).await;
                    return Err("it's retracted".into());
                }
                self.trim(session).await;
                Ok((record, read.content_type, bytes))
            }
            Ok(Fresh::Unchanged(bytes)) => {
                let ty = record.content_type.clone();
                Ok((record, ty, bytes))
            }
            Ok(Fresh::Large { .. }) => Err(too_large()),
            Err(Unread::Failed(why)) => Err(why),
            Err(Unread::Down(why)) => {
                if record.size as u64 > self.limits.copy {
                    return Err(too_large());
                }
                match record.kept {
                    true => self.copy(session, id).await,
                    false => None,
                }
                .map(|bytes| {
                    let ty = record.content_type.clone();
                    (record, ty, bytes)
                })
                .ok_or(format!("couldn't read it, and no copy is kept: {why}"))
            }
        }
    }

    /// The files of a site whose entry page is `entry` (ADR 34, 2026-12-22): every other file under the entry page's
    /// directory, read live, with their paths relative to it. At most `max_files` of them, together at most `room`
    /// bytes. Each is its path, its type and its bytes.
    pub async fn site_files(
        &self,
        session: Uuid,
        entry: &str,
        work_dir: &str,
        max_files: usize,
        room: u64,
    ) -> Result<Vec<(String, String, Bytes)>, String> {
        let whole = || {
            "the page's directory is the workspace's root or the session's working directory, which hold much more than a \
             site; put the site in a directory of its own"
                .to_owned()
        };
        let Some((dir, entry_name)) = entry.rsplit_once('/') else {
            return Err(whole());
        };
        if Some(dir) == workspace_path(work_dir, work_dir).ok().as_deref() {
            return Err(whole());
        }
        let unread = |e| match e {
            Unread::Failed(why) => why,
            Unread::Down(why) => {
                format!("couldn't read the site's files (they're read live): {why}")
            }
        };
        let listing = self.pods.list(session, dir).await.map_err(unread)?;
        // The page is one of the regular files listed, not a symlink to one elsewhere.
        if !listing.truncated && !listing.files.iter().any(|f| f.path == entry_name) {
            return Err(format!(
                "{entry} isn't a regular file in its directory (a symlink, say), so it can't be a site's page"
            ));
        }
        let files: Vec<_> = listing
            .files
            .into_iter()
            .filter(|f| f.path != entry_name)
            .collect();
        let too_many = || {
            format!(
                "a site has at most {} files, in directories at most 16 deep",
                max_files + 1
            )
        };
        if listing.truncated || files.len() > max_files {
            return Err(too_many());
        }
        let too_large = || {
            format!(
                "the site is over {} MB, larger than a publication may be",
                self.limits.copy / (1024 * 1024)
            )
        };
        if files.iter().map(|f| f.size).sum::<u64>() > room {
            return Err(too_large());
        }
        let mut read = Vec::with_capacity(files.len());
        let mut left = room;
        for file in files {
            let path = format!("{dir}/{}", file.path);
            let Live::Changed { mut bytes, .. } =
                self.pods.read(session, &path, None).await.map_err(unread)?
            else {
                return Err(format!("couldn't read {path}"));
            };
            let mut whole = Vec::new();
            while let Some(chunk) = bytes.next().await {
                let chunk = chunk.map_err(|e| format!("reading {path}: {e}"))?;
                if chunk.len() as u64 > left {
                    return Err(too_large());
                }
                left -= chunk.len() as u64;
                whole.extend_from_slice(&chunk);
            }
            let ty = content_type(&file.path, &whole);
            read.push((file.path, ty, Bytes::from(whole)));
        }
        Ok(read)
    }

    /// Reads a record's file from the pod, writing its copy when it changed, or confirming the copy when it didn't.
    async fn refresh(
        &self,
        session: Uuid,
        id: Uuid,
        path: &str,
        cached: Option<&ShownFile>,
    ) -> Result<Fresh, Unread> {
        let mut unless = cached.filter(|r| r.kept).map(|r| FileStamp {
            size: r.size as u64,
            mtime: r.mtime,
        });
        loop {
            let (stamp, mut bytes) = match self.pods.read(session, path, unless).await? {
                Live::Unchanged => match self.copy(session, id).await {
                    Some(bytes) => return Ok(Fresh::Unchanged(bytes)),
                    // The copy is gone after all: read it whole.
                    None if unless.is_some() => {
                        unless = None;
                        continue;
                    }
                    None => return Err(Unread::Down("the pod said unchanged, unasked".into())),
                },
                Live::Changed { stamp, bytes } => (stamp, bytes),
            };
            if stamp.size > self.limits.copy {
                let mut head = Vec::new();
                while head.len() < 16 {
                    match bytes.next().await {
                        Some(chunk) => head.extend_from_slice(&chunk.map_err(Unread::Down)?),
                        None => break,
                    }
                }
                if cached.is_some_and(|r| r.kept) {
                    self.drop_copy(session, id).await;
                }
                return Ok(Fresh::Large {
                    read: records::Read {
                        size: stamp.size as i64,
                        mtime: stamp.mtime,
                        content_type: content_type(path, &head),
                        kept: false,
                    },
                    head: head.into(),
                    rest: bytes,
                });
            }
            let mut whole = Vec::with_capacity(stamp.size as usize);
            while let Some(chunk) = bytes.next().await {
                whole.extend_from_slice(&chunk.map_err(Unread::Down)?);
            }
            let key = BlobKey::shown(session, id);
            let kept = match self.blobs.put(&key, whole.clone()).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(%session, shown = %id, error = %e, "keeping a shown file's copy");
                    false
                }
            };
            return Ok(Fresh::Whole {
                read: records::Read {
                    size: stamp.size as i64,
                    mtime: stamp.mtime,
                    content_type: content_type(path, &whole),
                    kept,
                },
                bytes: whole.into(),
            });
        }
    }

    /// A record's copy, if the store has it.
    async fn copy(&self, session: Uuid, id: Uuid) -> Option<Bytes> {
        match self.blobs.get(&BlobKey::shown(session, id)).await {
            Ok(Some(bytes)) => Some(bytes.into()),
            Ok(None) => {
                if let Err(e) = records::unkept(&self.db, id).await {
                    tracing::warn!(%session, shown = %id, error = %e, "noting a shown file's copy is gone");
                }
                None
            }
            Err(e) => {
                tracing::warn!(%session, shown = %id, error = %e, "reading a shown file's copy");
                None
            }
        }
    }

    /// Deletes a copy, and records it gone only once it is, so a delete that failed is tried again by the next trim.
    async fn drop_copy(&self, session: Uuid, id: Uuid) {
        if let Err(e) = self.blobs.delete(&BlobKey::shown(session, id)).await {
            tracing::warn!(%session, shown = %id, error = %e, "deleting a shown file's copy");
            return;
        }
        if let Err(e) = records::unkept(&self.db, id).await {
            tracing::warn!(%session, shown = %id, error = %e, "noting a shown file's copy is gone");
        }
    }

    /// Keeps the session's copies within [`SESSION_COPIES`], deleting the ones opened least recently.
    async fn trim(&self, session: Uuid) {
        let kept = match records::kept(&self.db, session).await {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!(%session, error = %e, "listing a session's shown copies");
                return;
            }
        };
        let mut total = 0u64;
        for (id, size) in kept {
            total += size as u64;
            if total > self.limits.session {
                self.drop_copy(session, id).await;
            }
        }
    }

    /// Deletes the copies whose record has gone or was retracted; ones whose key it can't read are left alone.
    pub async fn sweep(&self) -> anyhow::Result<usize> {
        let root = BlobKey::parse("shown")?;
        let entries = self.blobs.list(&root).await?;
        let mut keyed = Vec::new();
        for entry in entries {
            let mut parts = entry.key.as_str().split('/').skip(1);
            match (
                parts.next().and_then(|s| s.parse::<Uuid>().ok()),
                parts.next().and_then(|s| s.parse::<Uuid>().ok()),
                parts.next(),
            ) {
                (Some(_), Some(id), None) => keyed.push((id, entry.key)),
                _ => {
                    tracing::warn!(key = %entry.key, "a blob under shown/ that isn't a shown file's copy")
                }
            }
        }
        let ids: Vec<Uuid> = keyed.iter().map(|(id, _)| *id).collect();
        let held: std::collections::HashSet<Uuid> =
            records::held(&self.db, &ids).await?.into_iter().collect();
        let mut removed = 0;
        for (id, key) in keyed {
            if !held.contains(&id) {
                self.blobs.delete(&key).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// The session, if it's the owner's and not deleted.
async fn owned(db: &PgPool, owner: &str, session: Uuid) -> Result<db::SessionRow, ApiError> {
    db::owned_session(db, session, owner)
        .await?
        .filter(|s| s.deleted_at.is_none())
        .ok_or_else(|| ApiError::not_found("no such session"))
}

fn retracted(record: &ShownFile) -> ApiError {
    ApiError::new(
        sloppod_base::api_error::ErrorKind::Gone,
        format!(
            "the agent took it back: {}",
            record.retraction_reason.as_deref().unwrap_or_default()
        ),
    )
}

fn internal(e: sqlx::Error) -> String {
    tracing::warn!(error = %e, "a shown file's record");
    "sloppod couldn't record it; try again".into()
}

/// The file's name: its path's last segment.
fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn to_api(record: &ShownFile) -> api::ShownFile {
    api::ShownFile {
        id: record.id,
        session_id: record.session_id,
        path: record.path.clone(),
        name: name(&record.path).to_owned(),
        title: record.title.clone(),
        size: record.size as u64,
        content_type: record.content_type.clone(),
        read_at: record.read_at.to_rfc3339(),
        kept: record.kept,
        pane: pane_type(&record.content_type).is_some(),
        created_at: record.created_at.to_rfc3339(),
        retracted_at: record.retracted_at.map(|t| t.to_rfc3339()),
        retraction_reason: record.retraction_reason.clone(),
        gone: record.gone_at.is_some(),
        publication: None,
    }
}

pub fn port_to_api(record: &records::ShownPort) -> api::ShownPort {
    api::ShownPort {
        id: record.id,
        session_id: record.session_id,
        port: u16::try_from(record.port).unwrap_or_default(),
        title: record.title.clone(),
        created_at: record.created_at.to_rfc3339(),
        retracted_at: record.retracted_at.map(|t| t.to_rfc3339()),
        retraction_reason: record.retraction_reason.clone(),
    }
}

/// The header a served copy carries: when it was read from the pod.
pub const COPY_HEADER: &str = "sloppod-copy-read-at";

/// The response for a served file: inline with its own type, or as a download, never sniffed or run.
pub fn respond(served: Served, serve: Serve) -> Response {
    respond_with(served, serve, CSP)
}

/// How the files host serves a type: as itself where a browser shows it (raster images, SVG, HTML, PDF, text), or
/// `None` for anything else, which goes as an attachment.
pub fn pane_type(content_type: &str) -> Option<&str> {
    match content_type {
        ty if inline(ty) => Some(ty),
        "image/svg+xml" | "text/html" | "text/css" | "application/pdf" | "application/json" => {
            Some(content_type)
        }
        ty if ty.starts_with("text/") => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

/// The response for a served file, with `policy` as its `Content-Security-Policy`: the sandbox policy on the UI's
/// origin, the preview policy on the files host.
pub fn respond_with(served: Served, serve: Serve, policy: &str) -> Response {
    let download = || {
        (
            "application/octet-stream".to_owned(),
            attachment(name(&served.record.path)),
        )
    };
    let (content_type, disposition) = match serve {
        Serve::Inline => (served.content_type.clone(), "inline".to_owned()),
        Serve::Download => download(),
        Serve::Pane => match pane_type(&served.content_type) {
            Some(ty) => (ty.to_owned(), "inline".to_owned()),
            None => download(),
        },
    };
    let mut response = served.body.into_response();
    let headers = response.headers_mut();
    let value = |v: &str| HeaderValue::from_str(v).unwrap_or(HeaderValue::from_static("invalid"));
    headers.insert(header::CONTENT_TYPE, value(&content_type));
    headers.insert(header::CONTENT_DISPOSITION, value(&disposition));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, value(policy));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(read_at) = served.copy_of {
        headers.insert(COPY_HEADER, value(&read_at.to_rfc3339()));
    }
    response
}

/// `attachment; filename*=UTF-8''<name>`, the name percent-encoded, with an ASCII fallback.
pub fn attachment(name: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'.')
        .remove(b'-')
        .remove(b'_');
    let fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
        percent_encoding::utf8_percent_encode(name, SET)
    )
}

/// `GET /api/v1/sessions/{id}/shown`: the files and ports the session showed, oldest first, retracted ones included.
pub async fn list_api(
    State(state): State<AppState>,
    User(user): User,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<api::Shown>>, ApiError> {
    let mut all = Shown::of(&state).list_all(&user, id).await?;
    let live = sloppod_db::publications::live_of_session(&state.db, id).await?;
    crate::publications::attach(&state, &mut all, &live);
    Ok(Json(all))
}

#[derive(Debug, Default, Deserialize)]
pub struct OpenQuery {
    /// Present (`?download`) to download it, whatever its kind.
    download: Option<String>,
}

/// `GET /api/v1/sessions/{id}/shown/{shown}[?download]`: a shown raster image inline, or any shown file as a download.
pub async fn open_api(
    State(state): State<AppState>,
    User(user): User,
    Path((id, shown)): Path<(Uuid, Uuid)>,
    Query(query): Query<OpenQuery>,
) -> Result<Response, ApiError> {
    let serve = match query.download {
        Some(_) => Serve::Download,
        None => Serve::Inline,
    };
    let served = Shown::of(&state).open(&user, id, shown, serve).await?;
    Ok(respond(served, serve))
}

#[cfg(test)]
mod tests;
