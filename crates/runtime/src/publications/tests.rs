use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures::StreamExt;
use sloppod_contracts::blob::Memory;
use sloppod_protocol::link::FileStamp;

use super::*;
use crate::shown::{Live, Pods, Shown, Unread};

/// A workspace of files, up or down.
#[derive(Default)]
struct FakePods {
    files: Mutex<HashMap<String, (Vec<u8>, i64)>>,
    down: AtomicBool,
}

impl FakePods {
    fn write(&self, path: &str, bytes: &[u8], mtime: i64) {
        self.files
            .lock()
            .unwrap()
            .insert(format!("work/{path}"), (bytes.to_vec(), mtime));
    }
}

#[async_trait]
impl Pods for FakePods {
    async fn read(&self, _: Uuid, path: &str, unless: Option<FileStamp>) -> Result<Live, Unread> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Unread::Down("down".into()));
        }
        let Some((bytes, mtime)) = self.files.lock().unwrap().get(path).cloned() else {
            return Err(Unread::Failed(format!("{path} doesn't exist")));
        };
        let stamp = FileStamp {
            size: bytes.len() as u64,
            mtime,
        };
        if unless == Some(stamp) {
            return Ok(Live::Unchanged);
        }
        Ok(Live::Changed {
            stamp,
            bytes: futures::stream::iter([Ok(Bytes::from(bytes))]).boxed(),
        })
    }

    async fn listens(&self, _: Uuid, _: u16) -> Result<(), String> {
        Ok(())
    }

    async fn list(&self, _: Uuid, path: &str) -> Result<sloppod_protocol::link::Listing, Unread> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Unread::Down("down".into()));
        }
        let prefix = format!("{path}/");
        let mut files: Vec<_> = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(key, (bytes, _))| {
                let rest = key.strip_prefix(&prefix)?;
                (!rest.split('/').any(|s| s.starts_with('.'))).then(|| {
                    sloppod_protocol::link::ListedFile {
                        path: rest.to_owned(),
                        size: bytes.len() as u64,
                    }
                })
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(sloppod_protocol::link::Listing {
            files,
            truncated: false,
        })
    }
}

/// The notices sessions' agents were told, in order.
#[derive(Default)]
struct Told(Mutex<Vec<(Uuid, String)>>);

impl Told {
    fn take(&self) -> Vec<(Uuid, String)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[async_trait]
impl Notices for Told {
    async fn tell(&self, session: Uuid, text: String) {
        self.0.lock().unwrap().push((session, text));
    }
}

const BASE: &str = "https://pub.example";

struct Setup {
    told: Arc<Told>,
    pool: PgPool,
    pods: Arc<FakePods>,
    blobs: Arc<Memory>,
    shown: Shown,
    publications: Publications,
    credentials: Arc<Credentials>,
    session: db::SessionRow,
}

async fn setup(pool: PgPool, quota: u64) -> Setup {
    let id = sloppod_db::test_util::session(&pool, "dev").await;
    let session = db::get_session(&pool, id).await.unwrap().unwrap();
    let pods = Arc::new(FakePods::default());
    let blobs = Arc::new(Memory::default());
    let shown = Shown::new(pool.clone(), blobs.clone(), pods.clone());
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let credentials = Arc::new(
        Credentials::new(
            pool.clone(),
            crate::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap(),
    );
    let told = Arc::new(Told::default());
    let publications = Publications::new(pool.clone(), blobs.clone(), credentials.clone(), quota)
        .with_notices(told.clone());
    Setup {
        told,
        pool,
        pods,
        blobs,
        shown,
        publications,
        credentials,
        session,
    }
}

impl Setup {
    /// Shows `path` with `bytes`; its shown id.
    async fn show(&self, path: &str, bytes: &[u8], mtime: i64) -> Uuid {
        self.pods.write(path, bytes, mtime);
        self.shown
            .show_file(&self.session, path, None)
            .await
            .unwrap()
            .0
    }

    fn context(&self) -> SessionContext {
        SessionContext {
            session_id: self.session.id.to_string(),
            owner: self.session.owner.clone(),
            role: Default::default(),
            grants: Vec::new(),
        }
    }

    /// The payload `propose` files for a shown file.
    async fn payload(&self, shown: Uuid) -> Value {
        self.payload_of(shown, false).await.unwrap()
    }

    /// The payload `propose` files for a shown file, or for its site.
    async fn payload_of(&self, shown: Uuid, site: bool) -> Result<Value, String> {
        let (snapshot, _) = self
            .publications
            .freeze(&self.shown, &self.session, shown, site)
            .await?;
        let live = records::live_of_shown(&self.pool, shown).await.unwrap();
        Ok(json!({
            "shown": shown,
            "snapshot": snapshot.id,
            "name": snapshot.name,
            "site": snapshot.site,
            "files": snapshot.files,
            "update": live.is_some(),
        }))
    }

    /// Approves it as the UI does: a site with the count of files its review listed.
    /// The owner publishes a shown file from its card, as `publish_api` does.
    async fn publish_from_card(&self, shown: Uuid) -> Publication {
        let (snapshot, _) = self
            .publications
            .freeze(&self.shown, &self.session, shown, false)
            .await
            .unwrap();
        self.publications
            .publish(&snapshot, Expiry::At(None), true)
            .await
            .unwrap()
            .0
    }

    async fn approve(&self, payload: &Value) -> Value {
        let kind = Publish::new(self.publications.clone());
        let payload = match payload["site"].as_bool() {
            Some(true) => kind
                .edit(payload, &json!({"reviewed_files": payload["files"]}))
                .unwrap(),
            _ => payload.clone(),
        };
        kind.execute(&self.context(), Uuid::now_v7(), &payload)
            .await
            .unwrap()
    }

    /// The token and name of a publication's link.
    fn link_of(&self, publication: &Publication) -> (String, String) {
        let url = link("", &self.credentials, publication).unwrap();
        let mut parts = url.trim_start_matches("/public/").splitn(2, '/');
        (
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
        )
    }

    async fn get(&self, token: &str, name: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = self
            .publications
            .serve(
                token,
                name,
                Some("sloppod.example"),
                Some("http://sloppod.example"),
                Some("https://sloppod.example"),
                false,
            )
            .await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }
}

/// The bytes are frozen when it's proposed: approving publishes them, though the file changed since, and the public
/// link serves them without a login, with the sandbox policy.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn approving_publishes_the_bytes_frozen_when_proposed(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("out/report.html", b"<h1>v1</h1>", 1).await;
    let payload = s.payload(shown).await;
    assert_eq!(payload["update"], false);
    s.pods.write("out/report.html", b"<h1>v2, after</h1>", 2);
    // Nothing is public before it's approved.
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );

    let done = s.approve(&payload).await;
    assert!(
        !done.to_string().contains("/public/"),
        "the link stays out of the result: {done}"
    );
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);
    assert_eq!(name, "report.html");
    assert_eq!(token.len(), 43);
    // Only the token's hash and its sealed form are stored.
    assert_ne!(publication.token_hash, token.as_bytes());
    assert_eq!(publication.token_hash, token_hash(&token));

    let (status, headers, body) = s.get(&token, "report.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"<h1>v1</h1>");
    assert_eq!(headers[header::CONTENT_TYPE], "text/html");
    assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(headers["x-robots-tag"], "noindex");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=300");
    assert!(
        records::get(&s.pool, "dev", publication.id)
            .await
            .unwrap()
            .unwrap()
            .last_served_at
            .is_some()
    );
}

/// An unknown token, the wrong name, and a revoked link all get the same plain 404.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_link_that_isnt_live_finds_nothing(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("chart.png", b"\x89PNG\r\n\x1a\nrest", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);
    assert_eq!(s.get(&token, &name).await.0, StatusCode::OK);

    let missing = s.get(&new_token(), &name).await;
    let misnamed = s.get(&token, "other.png").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(misnamed.0, StatusCode::NOT_FOUND);
    assert_eq!(missing.2, misnamed.2);

    assert_eq!(
        s.publications
            .revoke(Which::One(publication.id))
            .await
            .unwrap()
            .len(),
        1
    );
    let revoked = s.get(&token, &name).await;
    assert_eq!(revoked.0, StatusCode::NOT_FOUND);
    assert_eq!(revoked.2, missing.2);
    // Revoking deletes the snapshot.
    assert!(
        s.blobs
            .get(&BlobKey::published(publication.snapshot_id))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records::snapshot(&s.pool, publication.snapshot_id)
            .await
            .unwrap()
            .is_none()
    );

    // Publishing it after that makes a new link.
    let payload = s.payload(shown).await;
    assert_eq!(payload["update"], false);
    s.approve(&payload).await;
    let again = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(s.link_of(&again).0, token);
}

/// Publishing the same file again keeps its link, which then serves the new snapshot; the old one goes.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn publishing_again_keeps_the_link(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("notes.txt", b"first", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let first = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&first);

    s.pods.write("notes.txt", b"second", 2);
    let payload = s.payload(shown).await;
    assert_eq!(payload["update"], true);
    let detail = Publish::new(s.publications.clone())
        .detail(&s.context(), &payload)
        .await
        .unwrap();
    assert_eq!(detail["previous_snapshot"], json!(first.snapshot_id));
    assert_eq!(detail["previous_content_type"], "text/plain; charset=utf-8");
    // Until it's approved, the link serves what was approved before.
    assert_eq!(s.get(&token, &name).await.2, b"first");

    s.approve(&payload).await;
    let second = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(s.get(&token, &name).await.2, b"second");
    assert!(
        records::snapshot(&s.pool, first.snapshot_id)
            .await
            .unwrap()
            .is_none()
    );
}

/// Retracting the file revokes its link, and a proposal approved after that publishes nothing.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn retracting_the_file_ends_its_link(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.svg", b"<svg/>", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);
    let pending = s.payload(shown).await;

    let answer = s
        .shown
        .retract(s.session.id, shown, "wrong chart")
        .await
        .unwrap();
    assert!(answer.contains("public link is revoked"), "{answer}");
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    let refused = Publish::new(s.publications.clone())
        .execute(&s.context(), Uuid::now_v7(), &pending)
        .await
        .unwrap_err();
    assert!(refused.0.contains("retracted"), "{}", refused.0);
}

/// Deleting or archiving the session revokes its links.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn deleting_the_session_ends_its_links(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"hello", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);
    db::mark_deleted(&s.pool, s.session.id).await.unwrap();
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );
}

/// A proposal approved once its session is archived publishes nothing, and a link left live by a release that archived
/// without revoking (a rollback) finds nothing.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_archived_sessions_files_are_not_published(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"hello", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);
    let pending = s.payload(shown).await;

    sqlx::query("update sessions set archived_at = now() where id = $1")
        .bind(s.session.id)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    // Waking it doesn't bring that link back.
    db::set_unarchived(&s.pool, s.session.id).await.unwrap();
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );

    db::set_archived(&s.pool, s.session.id).await.unwrap();
    let refused = Publish::new(s.publications.clone())
        .execute(&s.context(), Uuid::now_v7(), &pending)
        .await
        .unwrap_err();
    assert!(refused.0.contains("archived"), "{}", refused.0);
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );
}

/// Publishing again once a link has expired, before the sweep has revoked it, makes a new link rather than bringing
/// the expired one back.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn publishing_again_after_expiry_makes_a_new_link(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"first", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let first = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (old_token, name) = s.link_of(&first);
    sqlx::query("update publications set expires_at = now() - interval '1 second'")
        .execute(&s.pool)
        .await
        .unwrap();

    s.pods.write("a.txt", b"second", 2);
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let second = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(second.expires_at, None);
    assert_eq!(s.get(&old_token, &name).await.0, StatusCode::NOT_FOUND);
    let (token, name) = s.link_of(&second);
    assert_eq!(s.get(&token, &name).await.2, b"second");
}

/// Publishing again with the expiry kept (the card's Publish again) updates only the link it read, with the expiry
/// that link has as it's updated: a revocation, a new deadline or an expiry between the read and the write wins, and
/// no link is made or extended.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn keeping_the_expiry_never_makes_or_extends_a_link(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"first", 1).await;
    let soon = Utc::now() + chrono::Duration::hours(1);
    let (snapshot, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    let (first, _) = s
        .publications
        .publish(&snapshot, Expiry::At(Some(soon)), true)
        .await
        .unwrap();
    let freeze = || async {
        s.publications
            .freeze(&s.shown, &s.session, shown, false)
            .await
            .unwrap()
            .0
    };

    // Kept while it's live: the same link, serving the new bytes, with its expiry.
    s.pods.write("a.txt", b"second", 2);
    let snapshot = freeze().await;
    let (kept, updated) = s
        .publications
        .publish(&snapshot, Expiry::Keep(first.id), true)
        .await
        .unwrap();
    assert!(updated);
    assert_eq!(kept.id, first.id);
    assert_eq!(kept.snapshot_id, snapshot.id);
    assert_eq!(
        kept.expires_at.map(|t| t.timestamp_micros()),
        Some(soon.timestamp_micros())
    );

    // Another tab sets a later deadline after the card read the link: keeping keeps that one, not the one read.
    let snapshot = freeze().await;
    let later = Utc::now() + chrono::Duration::days(7);
    let again = freeze().await;
    let (changed, _) = s
        .publications
        .publish(&again, Expiry::At(Some(later)), true)
        .await
        .unwrap();
    let (kept, _) = s
        .publications
        .publish(&snapshot, Expiry::Keep(first.id), true)
        .await
        .unwrap();
    assert_eq!(kept.id, first.id);
    assert_eq!(kept.expires_at, changed.expires_at);

    // Another tab revokes it after the card read it: nothing is published, and its snapshot isn't kept.
    let snapshot = freeze().await;
    s.publications.revoke(Which::One(first.id)).await.unwrap();
    let refused = s
        .publications
        .publish(&snapshot, Expiry::Keep(first.id), true)
        .await
        .unwrap_err();
    assert_eq!(refused, LINK_ENDED);
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records::snapshot(&s.pool, snapshot.id)
            .await
            .unwrap()
            .is_none()
    );

    // One that expires after the read isn't brought back either.
    let snapshot = freeze().await;
    let (second, _) = s
        .publications
        .publish(&snapshot, Expiry::At(Some(soon)), true)
        .await
        .unwrap();
    assert_ne!(second.id, first.id);
    sqlx::query("update publications set expires_at = now() - interval '1 second' where id = $1")
        .bind(second.id)
        .execute(&s.pool)
        .await
        .unwrap();
    let snapshot = freeze().await;
    assert_eq!(
        s.publications
            .publish(&snapshot, Expiry::Keep(second.id), true)
            .await
            .unwrap_err(),
        LINK_ENDED
    );
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none_or(|p| p.expires_at.is_some_and(|at| at <= Utc::now()))
    );

    // Nor is a link that a newer one replaced: keeping names the one it read.
    let snapshot = freeze().await;
    let (third, _) = s
        .publications
        .publish(&snapshot, Expiry::At(None), true)
        .await
        .unwrap();
    let snapshot = freeze().await;
    assert_eq!(
        s.publications
            .publish(&snapshot, Expiry::Keep(first.id), true)
            .await
            .unwrap_err(),
        LINK_ENDED
    );
    assert_eq!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .unwrap()
            .snapshot_id,
        third.snapshot_id
    );
}

/// A proposal past the owner's quota is refused; snapshots count until the sweep deletes the ones nothing needs.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_quota_caps_snapshots(pool: PgPool) {
    let s = setup(pool, 10).await;
    let shown = s.show("a.txt", b"12345678", 1).await;
    let (first, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    let refused = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap_err();
    assert!(refused.contains("quota"), "{refused}");

    // Unneeded, and past its grace: the sweep deletes it, and there's room again.
    sqlx::query("update publication_snapshots set created_at = now() - interval '2 hours'")
        .execute(&s.pool)
        .await
        .unwrap();
    s.publications.sweep().await.unwrap();
    assert!(
        records::snapshot(&s.pool, first.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        s.blobs
            .get(&BlobKey::published(first.id))
            .await
            .unwrap()
            .is_none()
    );
    s.publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
}

/// The sweep keeps what a live publication serves and what an undecided proposal names, revokes expired publications,
/// and deletes a stored snapshot nothing recorded.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_sweep_keeps_what_is_needed(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"one", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let live = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let other = s.show("b.txt", b"two", 1).await;
    let pending = s.payload(other).await;
    sqlx::query(
        "insert into proposals (id, session_id, kind, status, payload) values ($1, $2, $3, 'pending', $4)",
    )
    .bind(Uuid::now_v7())
    .bind(s.session.id)
    .bind(KIND)
    .bind(&pending)
    .execute(&s.pool)
    .await
    .unwrap();
    let stray = Uuid::now_v7();
    s.blobs
        .put(&BlobKey::published(stray), b"x".to_vec())
        .await
        .unwrap();
    sqlx::query("update publication_snapshots set created_at = now() - interval '2 hours'")
        .execute(&s.pool)
        .await
        .unwrap();

    assert_eq!(s.publications.sweep().await.unwrap(), 1);
    assert!(
        s.blobs
            .get(&BlobKey::published(stray))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records::snapshot(&s.pool, live.snapshot_id)
            .await
            .unwrap()
            .is_some()
    );
    let pending_snapshot: Uuid = pending["snapshot"].as_str().unwrap().parse().unwrap();
    assert!(
        records::snapshot(&s.pool, pending_snapshot)
            .await
            .unwrap()
            .is_some()
    );

    sqlx::query("update publications set expires_at = now() - interval '1 second'")
        .execute(&s.pool)
        .await
        .unwrap();
    let (token, name) = s.link_of(&live);
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    s.publications.sweep().await.unwrap();
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records::snapshot(&s.pool, live.snapshot_id)
            .await
            .unwrap()
            .is_none()
    );
}

/// The agent can't hand the kind a payload: only the runtime's freeze makes one.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_kind_takes_no_payload_from_the_agent(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let kind = Publish::new(s.publications.clone());
    assert!(
        kind.prepare(&s.context(), json!({"snapshot": Uuid::now_v7()}))
            .await
            .is_err()
    );
    assert!(!kind.standing_approvable());
    // The owner may set an expiry, and nothing else.
    let payload = json!({"snapshot": Uuid::now_v7()});
    let later = (Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    assert_eq!(
        kind.edit(&payload, &json!({"expires_at": later})).unwrap()["expires_at"],
        json!(later)
    );
    assert!(
        kind.edit(&payload, &json!({"snapshot": Uuid::now_v7()}))
            .is_err()
    );
    assert!(
        kind.edit(&payload, &json!({"expires_at": "2000-01-01T00:00:00Z"}))
            .is_err()
    );

    // A snapshot of another session's isn't published by this one's proposal.
    let theirs = sloppod_db::test_util::session(&s.pool, "dev").await;
    let mut context = s.context();
    context.session_id = theirs.to_string();
    let shown = s.show("a.txt", b"one", 1).await;
    let payload = s.payload(shown).await;
    assert!(
        kind.execute(&context, Uuid::now_v7(), &payload)
            .await
            .is_err()
    );
}

/// The file is read once, live, or from its copy while the pod is down; a file too large for a copy is refused.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_parked_sessions_file_is_frozen_from_its_copy(pool: PgPool) {
    let s = setup(pool, 1 << 30).await;
    let shown = s.show("a.txt", b"kept", 1).await;
    s.pods.down.store(true, Ordering::SeqCst);
    let (snapshot, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    assert_eq!(
        s.blobs
            .get(&BlobKey::published(snapshot.id))
            .await
            .unwrap()
            .unwrap(),
        b"kept"
    );
}

#[test]
fn the_client_is_the_last_forwarded_address() {
    let peer: SocketAddr = "10.0.0.1:1234".parse().unwrap();
    let mut headers = HeaderMap::new();
    assert_eq!(client(&headers, peer), "10.0.0.1");
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("1.1.1.1, 2.2.2.2"),
    );
    assert_eq!(client(&headers, peer), "2.2.2.2");
}

#[test]
fn the_rate_is_limited_per_client() {
    let client = format!("test-{}", Uuid::new_v4());
    for _ in 0..RATE {
        assert!(within_rate(&client));
    }
    assert!(!within_rate(&client));
    assert!(within_rate(&format!("other-{}", Uuid::new_v4())));
}

/// Shows `site/index.html` with a stylesheet, an image in a subdirectory, a dotfile and a file outside the directory.
async fn site(s: &Setup) -> Uuid {
    s.pods.write(
        "site/style.css",
        b"body { background: url(img/logo.png) }",
        1,
    );
    s.pods
        .write("site/img/logo.png", b"\x89PNG\r\n\x1a\nlogo", 1);
    s.pods.write("site/.env", b"SECRET=1", 1);
    s.pods.write("site/.git/config", b"[core]", 1);
    s.pods.write("elsewhere.txt", b"not the site's", 1);
    s.show(
        "site/index.html",
        b"<link rel=stylesheet href=style.css><img src=img/logo.png>",
        1,
    )
    .await
}

/// A site's page loads its relative stylesheet and image from its own publication, under the site's policy; dotfiles
/// and files outside its directory aren't in it.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_site_serves_its_files_at_their_paths(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    s.pods.write("site/fonts/a.woff2", b"wOF2font", 1);
    let shown = site(&s).await;
    let payload = s.payload_of(shown, true).await.unwrap();
    assert_eq!(payload["files"], 4);
    let detail = Publish::new(s.publications.clone())
        .detail(&s.context(), &payload)
        .await
        .unwrap();
    let listed: Vec<&str> = detail["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        ["index.html", "fonts/a.woff2", "img/logo.png", "style.css"]
    );
    // An approval that doesn't say its review listed every file (a UI from before sites) doesn't publish it.
    let kind = Publish::new(s.publications.clone());
    // It's refused as it's approved, so the proposal stays pending; carrying it out checks again.
    for edits in [json!({}), json!({"reviewed_files": 1})] {
        assert!(kind.edit(&payload, &edits).is_err(), "{edits}");
    }
    assert!(
        kind.execute(&s.context(), Uuid::now_v7(), &payload)
            .await
            .is_err()
    );
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert!(publication.site);
    assert_eq!(publication.files, 4);
    let (token, name) = s.link_of(&publication);
    assert_eq!(name, "index.html");
    // Its assets are its own link's, never anything else on the host.
    let site_csp = site_policy(
        Some(&format!("http://sloppod.example/public/{token}/")),
        false,
    );
    assert!(
        site_csp.contains("img-src http://sloppod.example/public/"),
        "{site_csp}"
    );
    assert!(!site_csp.contains("'self'"), "{site_csp}");

    let (status, headers, body) = s.get(&token, "index.html").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with(b"<link rel=stylesheet"));
    assert_eq!(headers[header::CONTENT_SECURITY_POLICY], site_csp);
    // The directory's own path is its index.
    assert_eq!(s.get(&token, "").await.2, body);

    let (status, headers, body) = s.get(&token, "style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/css");
    assert_eq!(headers[header::CONTENT_SECURITY_POLICY], site_csp);
    assert!(body.starts_with(b"body"));
    let (status, headers, body) = s.get(&token, "img/logo.png").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(body, b"\x89PNG\r\n\x1a\nlogo");
    // A font loads in CORS mode from the sandboxed page's opaque origin.
    let (status, headers, body) = s.get(&token, "fonts/a.woff2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "font/woff2");
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert_eq!(body, b"wOF2font");
    // Every public file may be read by any origin (ADR 34, 2026-12-23): a web app a link is opened in fetches it.
    assert_eq!(
        s.get(&token, "style.css").await.1[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "*"
    );

    // Unknown paths, dot segments, dotfiles and what's outside the directory get the same plain 404 as no link.
    let missing = s.get(&new_token(), "index.html").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    for path in [
        "nope.css",
        ".env",
        ".git/config",
        "../elsewhere.txt",
        "img/../style.css",
        "/style.css",
        "img/",
        "img",
    ] {
        let got = s.get(&token, path).await;
        assert_eq!(got.0, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(got.2, missing.2, "{path}");
    }

    // A single file's publication serves nothing beside it.
    let single = s.show("site/style.css", b"body {}", 2).await;
    let payload = s.payload(single).await;
    s.approve(&payload).await;
    let single = records::live_of_shown(&s.pool, single)
        .await
        .unwrap()
        .unwrap();
    let (single_token, _) = s.link_of(&single);
    assert_eq!(
        s.get(&single_token, "style.css").await.1[header::CONTENT_SECURITY_POLICY],
        CSP
    );
    assert_eq!(
        s.get(&single_token, "img/logo.png").await.0,
        StatusCode::NOT_FOUND
    );
    // Nor is a single file named `index.html` served at its directory's path.
    let index = s.show("page/index.html", b"<p>page</p>", 1).await;
    let payload = s.payload(index).await;
    s.approve(&payload).await;
    let index = records::live_of_shown(&s.pool, index)
        .await
        .unwrap()
        .unwrap();
    let (index_token, _) = s.link_of(&index);
    assert_eq!(s.get(&index_token, "index.html").await.0, StatusCode::OK);
    assert_eq!(s.get(&index_token, "").await.0, StatusCode::NOT_FOUND);

    // A release from before sites publishes the entry page again as a single file: the link reads what it serves now.
    let older = records::Snapshot {
        id: Uuid::now_v7(),
        site: false,
        files: 1,
        ..records::snapshot(&s.pool, publication.snapshot_id)
            .await
            .unwrap()
            .unwrap()
    };
    assert!(
        records::add_snapshot(&s.pool, &older, u64::MAX)
            .await
            .unwrap()
    );
    sqlx::query("update publications set snapshot_id = $1 where id = $2")
        .bind(older.id)
        .bind(publication.id)
        .execute(&s.pool)
        .await
        .unwrap();
    let now = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert!(!now.site);
    assert_eq!(now.files, 1);

    // Nor does an older release that approves a site's proposal, which it can only show as its entry page: the link
    // serves the entry page alone, under the single file's policy.
    let (fresh, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, true)
        .await
        .unwrap();
    assert!(fresh.site);
    sqlx::query("update publications set snapshot_id = $1 where id = $2")
        .bind(fresh.id)
        .bind(publication.id)
        .execute(&s.pool)
        .await
        .unwrap();
    let (status, headers, _) = s.get(&token, "index.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(s.get(&token, "style.css").await.0, StatusCode::NOT_FOUND);
}

/// Publishing a site again replaces the whole set behind its link, and keeps it a site; revoking removes all of it.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_site_is_replaced_whole_and_revoked_whole(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = site(&s).await;
    let payload = s.payload_of(shown, true).await.unwrap();
    s.approve(&payload).await;
    let first = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, _) = s.link_of(&first);
    let first_files = records::snapshot_files(&s.pool, first.snapshot_id)
        .await
        .unwrap();
    // The owner's own Publish of the entry page alone is refused over a live site, checked as it publishes.
    let (single, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    let refused = s
        .publications
        .publish(&single, Expiry::At(None), true)
        .await
        .unwrap_err();
    assert!(refused.contains("proposal"), "{refused}");
    assert!(
        records::snapshot(&s.pool, single.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .unwrap()
            .site
    );
    assert_eq!(first_files.len(), 2);

    s.pods.files.lock().unwrap().remove("work/site/style.css");
    s.pods.write("site/new.css", b"p {}", 2);
    // Left out, `site` follows what's published.
    let publications = Publications::new(
        s.pool.clone(),
        s.blobs.clone(),
        s.credentials.clone(),
        1 << 20,
    );
    let live = records::live_of_shown(&s.pool, shown).await.unwrap();
    let site = live.is_some_and(|p| p.site);
    assert!(site);
    let (snapshot, _) = publications
        .freeze(&s.shown, &s.session, shown, site)
        .await
        .unwrap();
    publications
        .publish(&snapshot, Expiry::At(None), false)
        .await
        .unwrap();
    let second = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(s.get(&token, "new.css").await.0, StatusCode::OK);
    assert_eq!(s.get(&token, "style.css").await.0, StatusCode::NOT_FOUND);
    // The old set is gone, every file of it.
    for file in &first_files {
        assert!(
            s.blobs
                .get(&BlobKey::published_file(first.snapshot_id, file.n))
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        records::snapshot_files(&s.pool, first.snapshot_id)
            .await
            .unwrap()
            .is_empty()
    );

    s.publications.revoke(Which::One(second.id)).await.unwrap();
    for path in ["index.html", "new.css", "img/logo.png"] {
        assert_eq!(s.get(&token, path).await.0, StatusCode::NOT_FOUND, "{path}");
    }
    assert!(
        s.blobs
            .list(&BlobKey::published_all())
            .await
            .unwrap()
            .is_empty()
    );
}

/// A site is within the same limits as a file: its page can't be at the workspace's root, the whole set counts
/// towards the quota, and the sweep deletes a site's files with no record.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_site_is_limited_and_swept(pool: PgPool) {
    let s = setup(pool, 100).await;
    let root = s.show("index.html", b"<p>root</p>", 1).await;
    let refused = s.payload_of(root, true).await.unwrap_err();
    assert!(refused.contains("working directory"), "{refused}");

    let shown = site(&s).await;
    let refused = s.payload_of(shown, true).await.unwrap_err();
    assert!(refused.contains("quota"), "{refused}");
    // The page alone fits.
    s.payload_of(shown, false).await.unwrap();

    let orphan = Uuid::now_v7();
    s.blobs
        .put(&BlobKey::published_file(orphan, 1), b"left".to_vec())
        .await
        .unwrap();
    s.publications.sweep().await.unwrap();
    assert!(
        s.blobs
            .get(&BlobKey::published_file(orphan, 1))
            .await
            .unwrap()
            .is_none()
    );
}

/// A page's policy at its link, requested on `host`.
async fn policy(
    publications: &Publications,
    token: &str,
    name: &str,
    host: Option<&str>,
) -> String {
    let origin = host.map(|h| format!("http://{h}"));
    let response = publications
        .serve(token, name, host, origin.as_deref(), None, false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_owned()
}

/// On a publish host of its own, a page's inline scripts run, still in an opaque origin and with no requests. Requested
/// on any other host (the UI's may route `/public/` too), or with no such host, they don't.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn scripts_run_only_on_a_publish_host_of_its_own(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s
        .show("tool.html", b"<script>document.title = 'ran'</script>", 1)
        .await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);

    let scripted = s
        .publications
        .clone()
        .with_scripts_on(Some("publish.example".into()));
    assert_eq!(
        policy(&scripted, &token, &name, Some("publish.example")).await,
        SCRIPTED_CSP
    );
    assert_eq!(
        policy(&scripted, &token, &name, Some("sloppod.example")).await,
        CSP
    );
    assert_eq!(policy(&scripted, &token, &name, None).await, CSP);
    assert_eq!(
        policy(&s.publications, &token, &name, Some("publish.example")).await,
        CSP
    );

    for directive in [
        "sandbox allow-scripts",
        "script-src 'unsafe-inline'",
        "default-src 'none'",
        "webrtc 'block'",
    ] {
        assert!(SCRIPTED_CSP.contains(directive), "{directive}");
    }
    assert!(!SCRIPTED_CSP.contains("allow-same-origin"));
    assert!(!CSP.contains("script-src") && !CSP.contains("allow-scripts"));
}

/// Scripts run on `SLOPPOD_PUBLISH_URL`'s host only when it isn't the UI's: `SLOPPOD_PUBLIC_URL`'s or an allowed
/// origin's, on any port, since cookies don't keep ports apart.
#[test]
fn the_publish_host_runs_scripts_only_apart_from_the_ui() {
    let none: [&str; 0] = [];
    assert_eq!(
        publish_host("https://Publish.Example", ["https://sloppod.example"]).as_deref(),
        Some("publish.example")
    );
    assert_eq!(
        publish_host("https://publish.example", none).as_deref(),
        Some("publish.example")
    );
    assert_eq!(
        publish_host("https://sloppod.example", ["https://sloppod.example"]),
        None
    );
    assert_eq!(
        publish_host("https://sloppod.example:8443", ["https://sloppod.example"]),
        None
    );
    assert_eq!(
        publish_host(
            "https://ui.example",
            ["https://sloppod.example", "https://ui.example"]
        ),
        None
    );

    let host = |h: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(h).unwrap());
        request_host(&headers, &Uri::from_static("/public/t/n"))
    };
    assert_eq!(
        host("Publish.Example:443").as_deref(),
        Some("publish.example")
    );
    assert_eq!(host("publish.example").as_deref(), Some("publish.example"));
    assert_eq!(
        request_host(
            &HeaderMap::new(),
            &Uri::from_static("https://publish.example/public/t/n")
        )
        .as_deref(),
        Some("publish.example")
    );
}

/// A page with a `<script>` proposed where published pages run none: the agent's answer and the owner's note say so.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_script_that_wont_run_is_told(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let page = s
        .show("chart.html", b"<h1>chart</h1><SCRIPT src=x></SCRIPT>", 1)
        .await;
    let plain = s.show("plain.html", b"<h1>no scripts</h1>", 1).await;
    let text = s.show("notes.txt", b"<script> in prose", 1).await;
    let lookalike = s
        .show("words.html", b"<p>a <scripture> reading, <scripts></p>", 1)
        .await;
    let s = &s;
    let frozen = |id| async move {
        s.publications
            .freeze(&s.shown, &s.session, id, false)
            .await
            .unwrap()
            .1
    };
    assert!(frozen(page).await);
    assert!(!frozen(plain).await);
    assert!(!frozen(text).await, "only HTML and SVG run scripts");
    assert!(!frozen(lookalike).await, "a tag only named like one");

    let id = Uuid::now_v7();
    assert!(
        proposed(id, false, None, true).contains("seems to have a `<script>`, which won't run")
    );
    assert!(!proposed(id, false, None, false).contains("<script>"));
    let kind = Publish::new(s.publications.clone());
    let note = kind
        .proposed_note(&json!({"update": false, "scripts_off": true}))
        .unwrap();
    assert!(
        note.contains("seems to have a `<script>`, which won't run"),
        "{note}"
    );
    let note = kind.proposed_note(&json!({"update": false})).unwrap();
    assert!(!note.contains("<script>"), "{note}");
}

/// Freezing files at once can't take the owner past their quota between them: only one of two that fit alone is kept.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn freezing_at_once_stays_within_the_quota(pool: PgPool) {
    let s = setup(pool, 10).await;
    let a = s.show("a.txt", b"12345678", 1).await;
    let b = s.show("b.txt", b"87654321", 1).await;
    let freezes = futures::future::join_all((0..8).map(|i| {
        let shown = if i % 2 == 0 { a } else { b };
        s.publications.freeze(&s.shown, &s.session, shown, false)
    }))
    .await;
    assert_eq!(
        freezes.iter().filter(|f| f.is_ok()).count(),
        1,
        "{freezes:?}"
    );
    assert!(
        freezes
            .iter()
            .filter_map(|f| f.as_ref().err())
            .all(|e| e.contains("quota"))
    );
    let (held,): (Option<i64>,) =
        sqlx::query_as("select sum(size)::bigint from publication_snapshots")
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(held, Some(8));
}

/// A snapshot whose bytes couldn't be stored gives its room in the quota back.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_snapshot_that_isnt_stored_frees_its_room(pool: PgPool) {
    let s = setup(pool, 10).await;
    let shown = s.show("a.txt", b"12345678", 1).await;
    let failing = Publications::new(
        s.pool.clone(),
        Arc::new(FailingPuts),
        s.credentials.clone(),
        10,
    );
    let refused = failing
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap_err();
    assert!(refused.contains("couldn't store"), "{refused}");
    s.publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
}

/// A blob store whose writes fail.
struct FailingPuts;

#[async_trait]
impl BlobStore for FailingPuts {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("failing")
    }
    async fn put(&self, _: &BlobKey, _: Vec<u8>) -> sloppod_contracts::Result<()> {
        Err(Error::new("down"))
    }
    async fn get(&self, _: &BlobKey) -> sloppod_contracts::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    async fn delete(&self, _: &BlobKey) -> sloppod_contracts::Result<()> {
        Ok(())
    }
    async fn list(
        &self,
        _: &BlobKey,
    ) -> sloppod_contracts::Result<Vec<sloppod_contracts::blob::BlobEntry>> {
        Ok(Vec::new())
    }
}

/// Only `/public/{token}/` and `/public/{token}/{*path}` reach the handler (which 404s a path the snapshot lacks); any
/// other path under `/public` gets the plain `404`, never the UI the app falls back to.
#[tokio::test]
async fn malformed_public_paths_are_not_found() {
    use tower::ServiceExt;
    let app = routes(axum::routing::get(|| async { "served" })).fallback(|| async { "the ui" });
    let get = |path: &'static str| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(axum::http::Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let cache = response.headers().get(header::CACHE_CONTROL).cloned();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, cache, body)
        }
    };
    for path in [
        "/public/token/name.html",
        "/public/token/",
        "/public/token/dir/",
        "/public/token/img/logo.png",
    ] {
        let (status, _, body) = get(path).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, &b"served"[..]),
            "{path}"
        );
    }
    for path in ["/public", "/public/", "/public/token"] {
        let (status, cache, body) = get(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(cache, Some(HeaderValue::from_static("no-store")), "{path}");
        assert_eq!(&body[..], b"not found", "{path}");
    }
    assert_eq!(get("/publicity").await.2, &b"the ui"[..]);
}

/// The limiter forgets addresses whose window has passed once a window, and tracks no more than its capacity.
#[test]
fn the_rate_limiter_is_bounded() {
    let start = Instant::now();
    let mut rates = Rates::new(2, start);
    assert!(rates.allow("a", start));
    assert!(rates.allow("b", start));
    // Full: a new address is refused, the ones it tracks aren't.
    assert!(!rates.allow("c", start));
    assert!(rates.allow("a", start));
    // A window on, the prune makes room.
    let later = start + RATE_WINDOW;
    assert!(rates.allow("c", later));
    assert_eq!(rates.clients.len(), 1);
}

/// The agent hears its file's link when it's published, by its proposal or by the owner from the card, and that the
/// link is gone when the owner revokes it or it expires; the proposal's result never holds the link.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_hears_of_its_links(pool: PgPool) {
    let mut s = setup(pool, 1 << 20).await;
    s.publications = s.publications.clone().with_links(BASE);
    let shown = s.show("out/report.html", b"<h1>v1</h1>", 1).await;
    let payload = s.payload(shown).await;
    let done = s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, _) = s.link_of(&publication);
    let url = format!("{BASE}/public/{token}/report.html");
    assert!(!done.to_string().contains(&token), "{done}");
    assert!(
        done["message"]
            .as_str()
            .unwrap()
            .contains("tells you its link in a notice"),
        "{done}"
    );
    assert_eq!(
        s.told.take(),
        [(
            s.session.id,
            format!(
                "sloppod: report.html is published at {url} (publication {})",
                publication.id
            )
        )]
    );

    // Published again by the owner from the card: the same link, now serving the file as it is.
    s.pods.write("out/report.html", b"<h1>v2</h1>", 2);
    s.publish_from_card(shown).await;
    assert_eq!(
        s.told.take(),
        [(
            s.session.id,
            format!(
                "sloppod: the user published report.html again: {url} (publication {}) now serves the file as it is now",
                publication.id
            )
        )]
    );

    s.publications
        .revoke_by_owner(publication.id)
        .await
        .unwrap();
    assert_eq!(
        s.told.take(),
        [(
            s.session.id,
            format!(
                "sloppod: report.html's public link (publication {}) was revoked; it serves nothing now, so don't \
                 offer it again",
                publication.id
            )
        )]
    );
    // Revoking it again tells nothing more.
    s.publications
        .revoke_by_owner(publication.id)
        .await
        .unwrap();
    assert!(s.told.take().is_empty());

    // A first publication from the card gives a new link; its expiry is told too.
    let again = s.publish_from_card(shown).await;
    let (new_token, _) = s.link_of(&again);
    assert_ne!(new_token, token);
    assert_eq!(
        s.told.take(),
        [(
            s.session.id,
            format!(
                "sloppod: the user published report.html at {BASE}/public/{new_token}/report.html (publication {})",
                again.id
            )
        )]
    );
    sqlx::query("update publications set expires_at = now() - interval '1 second' where id = $1")
        .bind(again.id)
        .execute(&s.pool)
        .await
        .unwrap();
    s.publications.sweep().await.unwrap();
    assert_eq!(
        s.told.take(),
        [(
            s.session.id,
            format!(
                "sloppod: report.html's public link (publication {}) expired; it serves nothing now, so don't \
                 offer it again",
                again.id
            )
        )]
    );
}

/// With no public URL configured, the link is a path on sloppod's own host, and the notice says so rather than hand the
/// agent something that points nowhere once pasted elsewhere.
#[test]
fn a_link_without_a_base_is_told_as_a_path() {
    let now = Utc::now();
    let publication = Publication {
        id: Uuid::now_v7(),
        owner: "dev".into(),
        session_id: Uuid::now_v7(),
        shown_id: Uuid::now_v7(),
        name: "index.html".into(),
        token_hash: Vec::new(),
        sealed_token: Vec::new(),
        snapshot_id: Uuid::now_v7(),
        content_type: "text/html".into(),
        size: 1,
        created_at: now,
        updated_at: now,
        expires_at: None,
        last_served_at: None,
        revoked_at: None,
        site: false,
        files: 1,
        views_left: None,
        handler: None,
    };
    let path = "/public/t/index.html";
    let told = published_notice(path, &publication, false, By::Proposal);
    assert!(
        told.starts_with(&format!(
            "sloppod: index.html is published at {path} (publication {})",
            publication.id
        )),
        "{told}"
    );
    assert!(told.contains("a path on sloppod's own host"), "{told}");
    assert!(
        told.contains("copies the whole link from the file's card"),
        "{told}"
    );
    let full = published_notice(
        "https://pub.example/public/t/index.html",
        &publication,
        false,
        By::Proposal,
    );
    assert!(!full.contains("a path"), "{full}");
}

/// A page names its preview image as a path in its own site; served, the page's `og:image` is an absolute URL under its
/// link, which an unfurler fetches and gets the image from. The snapshot keeps the bytes as approved.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_page_s_preview_image_is_at_an_absolute_url_under_its_link(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    s.pods
        .write("card/preview.png", b"\x89PNG\r\n\x1a\npreview", 1);
    let page = br#"<html><head><title>Report</title>
<meta property="og:title" content="Report">
<meta property="og:image" content="preview.png">
<meta name="twitter:card" content="summary_large_image">
</head><body>hi</body></html>"#;
    let shown = s.show("card/index.html", page, 1).await;
    let payload = s.payload_of(shown, true).await.unwrap();
    s.approve(&payload).await;
    let publication = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    let (token, name) = s.link_of(&publication);

    let (status, _, body) = s.get(&token, &name).await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    let image = body
        .split(r#"<meta property="og:image" content=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    let prefix = format!("https://sloppod.example/public/{token}/");
    let path = image
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("{image}"));
    let (status, headers, bytes) = s.get(&token, path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(bytes, b"\x89PNG\r\n\x1a\npreview");

    // On a publish URL of their own, links point there whichever host the request came on.
    let elsewhere = s.publications.clone().with_links("https://pub.example/");
    let response = elsewhere
        .serve(
            &token,
            &name,
            Some("sloppod.example"),
            None,
            Some("http://sloppod.example"),
            false,
        )
        .await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        body.contains(&format!(
            r#"content="https://pub.example/public/{token}/preview.png""#
        )),
        "{body}"
    );
    // The frozen bytes are what was approved.
    let frozen = s
        .blobs
        .get(&BlobKey::published(publication.snapshot_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&frozen[..], &page[..]);
}

/// Preview URLs point at the scheme and host the gateway says the request was made on.
#[test]
fn the_request_root_is_its_forwarded_scheme_and_host() {
    let uri: Uri = "/public/t/index.html".parse().unwrap();
    let headers = |pairs: &[(&'static str, &str)]| {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    };
    let root = |pairs| request_root(&headers(pairs), &uri);
    assert_eq!(
        root(&[("host", "Pub.Example:8443"), ("x-forwarded-proto", "https")]).as_deref(),
        Some("https://pub.example:8443")
    );
    assert_eq!(
        root(&[("host", "pub.example")]).as_deref(),
        Some("http://pub.example")
    );
    assert_eq!(
        root(&[("host", "pub.example"), ("x-forwarded-proto", "javascript")]).as_deref(),
        Some("http://pub.example")
    );
    assert_eq!(root(&[("host", "a@b")]), None);
}

/// An explicit port that's HTTP's default is kept when the request was made over HTTPS.
#[test]
fn the_request_root_keeps_a_port_that_isnt_its_scheme_s_default() {
    let uri: Uri = "/public/t/index.html".parse().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("pub.example:80"));
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    assert_eq!(
        request_root(&headers, &uri).as_deref(),
        Some("https://pub.example:80")
    );
    headers.insert("host", HeaderValue::from_static("pub.example:443"));
    assert_eq!(
        request_root(&headers, &uri).as_deref(),
        Some("https://pub.example")
    );
}

/// A kept link that a site replaced has ended: publishing again at it says so, not that the site is reviewed.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_kept_link_a_site_replaced_has_ended(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = site(&s).await;
    let (single, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    let (first, _) = s
        .publications
        .publish(&single, Expiry::At(None), true)
        .await
        .unwrap();
    s.publications.revoke(Which::One(first.id)).await.unwrap();
    let payload = s.payload_of(shown, true).await.unwrap();
    s.approve(&payload).await;
    let (single, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    assert_eq!(
        s.publications
            .publish(&single, Expiry::Keep(first.id), true)
            .await
            .unwrap_err(),
        LINK_ENDED
    );
    assert!(
        records::live_of_shown(&s.pool, shown)
            .await
            .unwrap()
            .unwrap()
            .site
    );
}

/// Publishing again after a link expired, before the sweep revoked it, ends that link in the same transaction that makes
/// a new one: the agent hears it expired, then the new link, and the sweep tells nothing more.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn publishing_after_an_unswept_expiry_tells_the_old_link_ended(pool: PgPool) {
    let mut s = setup(pool, 1 << 20).await;
    s.publications = s.publications.clone().with_links(BASE);
    let shown = s.show("notes.txt", b"first", 1).await;
    let payload = s.payload(shown).await;
    s.approve(&payload).await;
    let first = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    s.told.take();
    sqlx::query("update publications set expires_at = now() - interval '1 second' where id = $1")
        .bind(first.id)
        .execute(&s.pool)
        .await
        .unwrap();

    s.pods.write("notes.txt", b"second", 2);
    let second = s.publish_from_card(shown).await;
    assert_ne!(second.id, first.id);
    let (token, _) = s.link_of(&second);
    assert_eq!(
        s.told.take(),
        [
            (
                s.session.id,
                format!(
                    "sloppod: notes.txt's public link (publication {}) expired; it serves nothing now, so don't \
                     offer it again",
                    first.id
                )
            ),
            (
                s.session.id,
                format!(
                    "sloppod: the user published notes.txt at {BASE}/public/{token}/notes.txt (publication {})",
                    second.id
                )
            ),
        ]
    );
    s.publications.sweep().await.unwrap();
    assert!(s.told.take().is_empty());
}

impl Setup {
    /// A HEAD of a public link, as `serve` answers it.
    async fn head(&self, token: &str, name: &str) -> StatusCode {
        self.publications
            .serve(token, name, Some("sloppod.example"), None, None, true)
            .await
            .status()
    }
}

/// A view limit counts each GET answered with the file, not a HEAD; the last view revokes the link and deletes its
/// snapshot, and then the link is a plain 404. Every answer may be read by any origin, for web apps that open a URL.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_view_limit_revokes_the_link_at_its_last_view(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("part.3mf", b"model", 1).await;
    let (snapshot, _) = s
        .publications
        .freeze(&s.shown, &s.session, shown, false)
        .await
        .unwrap();
    let (publication, _) = s
        .publications
        .publish_as(
            &snapshot,
            Expiry::At(None),
            true,
            Opening {
                views: Some(2),
                handler: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(publication.views_left, Some(2));
    let (token, name) = s.link_of(&publication);

    assert_eq!(s.head(&token, &name).await, StatusCode::OK);
    let (status, headers, body) = s.get(&token, &name).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"model"[..]));
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        records::get(&s.pool, "dev", publication.id)
            .await
            .unwrap()
            .unwrap()
            .views_left,
        Some(1)
    );

    let (status, _, body) = s.get(&token, &name).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"model"[..]));
    let ended = records::get(&s.pool, "dev", publication.id)
        .await
        .unwrap()
        .unwrap();
    assert!(ended.revoked_at.is_some());
    assert_eq!(ended.views_left, Some(0));
    assert!(
        records::snapshot(&s.pool, snapshot.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        s.blobs
            .get(&BlobKey::published(snapshot.id))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.head(&token, &name).await, StatusCode::NOT_FOUND);
    // The agent heard it published, then that its link ended at the last view.
    let told = s.told.take();
    assert_eq!(
        told.last().map(|(_, text)| text.as_str()),
        Some(
            format!(
                "sloppod: part.3mf's public link (publication {}) was revoked; it serves nothing now, so don't offer \
                 it again",
                publication.id
            )
            .as_str()
        )
    );
}

/// A view is taken only of the snapshot a request read: once the link was published again, it's read again.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_view_is_taken_of_the_snapshot_read(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"first", 1).await;
    let freeze = || async {
        s.publications
            .freeze(&s.shown, &s.session, shown, false)
            .await
            .unwrap()
            .0
    };
    let limited = Opening {
        views: Some(1),
        handler: None,
    };
    let first = freeze().await;
    let (publication, _) = s
        .publications
        .publish_as(&first, Expiry::At(None), true, limited)
        .await
        .unwrap();
    s.pods.write("a.txt", b"second", 2);
    let (again, _) = s
        .publications
        .publish_as(&freeze().await, Expiry::At(None), true, limited)
        .await
        .unwrap();
    assert_eq!(
        records::take_view(&s.pool, publication.id, first.id)
            .await
            .unwrap(),
        records::View::None
    );
    assert_eq!(
        records::take_view(&s.pool, publication.id, again.snapshot_id)
            .await
            .unwrap(),
        records::View::Last(again.snapshot_id)
    );
}

/// Opening a file in an app publishes it at a link of its own each time, leaving the file's link, its snapshot and its
/// place on the card as they were; publishing the file again doesn't touch the app's link either.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn opening_in_an_app_leaves_the_files_link_alone(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("part.3mf", b"first", 1).await;
    let freeze = || async {
        s.publications
            .freeze(&s.shown, &s.session, shown, false)
            .await
            .unwrap()
            .0
    };
    let (link, _) = s
        .publications
        .publish(&freeze().await, Expiry::At(None), true)
        .await
        .unwrap();
    let publications = &s.publications;
    let open = |snapshot: Snapshot| async move {
        publications
            .publish_as(
                &snapshot,
                Expiry::At(Some(Utc::now() + handlers::OPEN_FOR)),
                true,
                Opening {
                    views: Some(1),
                    handler: Some("OrcaSlicer"),
                },
            )
            .await
            .unwrap()
    };
    s.pods.write("part.3mf", b"second", 2);
    let (first, updated) = open(freeze().await).await;
    assert!(!updated);
    let (second, _) = open(freeze().await).await;
    assert_ne!(first.id, link.id);
    assert_ne!(first.id, second.id);
    assert_eq!(first.handler.as_deref(), Some("OrcaSlicer"));

    // The file's link is still the one the card shows, serving what it did.
    let live = records::live_of_shown(&s.pool, shown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((live.id, live.snapshot_id), (link.id, link.snapshot_id));
    let on_card = records::live_of_session(&s.pool, s.session.id)
        .await
        .unwrap();
    assert_eq!(
        on_card.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![link.id]
    );
    let (token, name) = s.link_of(&link);
    assert_eq!(s.get(&token, &name).await.2, b"first");

    // The app's link serves the file as it was opened, once.
    let (token, name) = s.link_of(&first);
    assert_eq!(s.get(&token, &name).await.2, b"second");
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);

    // The agent hears nothing of links made to open the file in an app.
    assert!(
        s.told
            .take()
            .iter()
            .all(|(_, text)| !text.contains(&first.id.to_string())
                && !text.contains(&second.id.to_string()))
    );

    // Publishing the file again moves only its own link.
    s.pods.write("part.3mf", b"third", 3);
    let (again, updated) = s
        .publications
        .publish(&freeze().await, Expiry::At(None), true)
        .await
        .unwrap();
    assert!(updated);
    assert_eq!(again.id, link.id);
    let (token, name) = s.link_of(&second);
    assert_eq!(s.get(&token, &name).await.2, b"second");

    // Retracting the file revokes all of them.
    s.publications.revoke(Which::OfShown(shown)).await.unwrap();
    assert!(
        records::list(&s.pool, "dev")
            .await
            .unwrap()
            .iter()
            .all(|p| p.revoked_at.is_some())
    );
}

/// Publishing the file's link again with a view limit sets it; without one keeps the limit it has.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn publishing_again_keeps_a_view_limit_unless_given_one(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("a.txt", b"first", 1).await;
    let freeze = || async {
        s.publications
            .freeze(&s.shown, &s.session, shown, false)
            .await
            .unwrap()
            .0
    };
    let limited = |n| Opening {
        views: Some(n),
        handler: None,
    };
    let (first, _) = s
        .publications
        .publish_as(&freeze().await, Expiry::At(None), true, limited(5))
        .await
        .unwrap();
    assert_eq!(first.views_left, Some(5));
    let (again, _) = s
        .publications
        .publish(&freeze().await, Expiry::At(None), true)
        .await
        .unwrap();
    assert_eq!((again.id, again.views_left), (first.id, Some(5)));
    let (kept, _) = s
        .publications
        .publish_as(&freeze().await, Expiry::Keep(first.id), true, limited(9))
        .await
        .unwrap();
    assert_eq!((kept.id, kept.views_left), (first.id, Some(9)));
    let (set, _) = s
        .publications
        .publish_as(&freeze().await, Expiry::At(None), true, limited(2))
        .await
        .unwrap();
    assert_eq!(set.views_left, Some(2));
}

/// A release before handler publications republishes every live row of a shown file, so during a rolling deploy or
/// after a rollback, the file's link and an app's can share a snapshot: revoking the app's leaves the file's serving.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn revoking_one_of_two_links_on_a_snapshot_keeps_it(pool: PgPool) {
    let s = setup(pool, 1 << 20).await;
    let shown = s.show("part.3mf", b"model", 1).await;
    let freeze = || async {
        s.publications
            .freeze(&s.shown, &s.session, shown, false)
            .await
            .unwrap()
            .0
    };
    let (link, _) = s
        .publications
        .publish(&freeze().await, Expiry::At(None), true)
        .await
        .unwrap();
    let (opened, _) = s
        .publications
        .publish_as(
            &freeze().await,
            Expiry::At(None),
            true,
            Opening {
                views: Some(1),
                handler: Some("OrcaSlicer"),
            },
        )
        .await
        .unwrap();
    // What the earlier release's republish leaves: both rows on one snapshot.
    sqlx::query("update publications set snapshot_id = $1 where id = $2")
        .bind(link.snapshot_id)
        .bind(opened.id)
        .execute(&s.pool)
        .await
        .unwrap();
    let (token, name) = s.link_of(&opened);
    assert_eq!(s.get(&token, &name).await.0, StatusCode::OK);
    assert_eq!(s.get(&token, &name).await.0, StatusCode::NOT_FOUND);
    let (token, name) = s.link_of(&link);
    assert_eq!(s.get(&token, &name).await.2, b"model");
}
