use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use sloppod_contracts::blob::Memory;

use super::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really the rest of a PNG";

/// Stands in for session pods: a workspace of files, up or down, that records what each read said it had.
#[derive(Default)]
struct FakePods {
    files: Mutex<HashMap<String, (Vec<u8>, i64)>>,
    down: AtomicBool,
    asked: Mutex<Vec<Option<FileStamp>>>,
    listening: Mutex<Vec<u16>>,
}

impl FakePods {
    fn write(&self, path: &str, bytes: &[u8], mtime: i64) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), (bytes.to_vec(), mtime));
    }
}

#[async_trait]
impl Pods for FakePods {
    async fn read(
        &self,
        _session: Uuid,
        path: &str,
        unless: Option<FileStamp>,
    ) -> Result<Live, Unread> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Unread::Down(
                "the session's pod isn't connected to sloppod right now".into(),
            ));
        }
        self.asked.lock().unwrap().push(unless);
        if path == "work/dir" {
            return Err(Unread::Failed(format!("{path} is a directory")));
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
        let chunks: Vec<Result<Bytes, String>> = bytes
            .chunks(7)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Ok(Live::Changed {
            stamp,
            bytes: futures::stream::iter(chunks).boxed(),
        })
    }

    async fn listens(&self, _session: Uuid, port: u16) -> Result<(), String> {
        match self.listening.lock().unwrap().contains(&port) {
            true => Ok(()),
            false => Err(format!("nothing is listening on port {port}")),
        }
    }
}

struct Setup {
    shown: Shown,
    pods: Arc<FakePods>,
    blobs: Arc<Memory>,
    session: db::SessionRow,
}

async fn setup(pool: &PgPool) -> Setup {
    let id = sloppod_db::test_util::session(pool, "dev").await;
    let session = db::get_session(pool, id).await.unwrap().unwrap();
    let pods = Arc::new(FakePods::default());
    let blobs = Arc::new(Memory::default());
    let shown = Shown::new(pool.clone(), blobs.clone(), pods.clone());
    Setup {
        shown,
        pods,
        blobs,
        session,
    }
}

/// The shown id an answer names.
fn shown_id(answer: &str) -> Uuid {
    let start = answer.find("(shown ").expect("an id") + "(shown ".len();
    answer[start..start + 36].parse().unwrap()
}

async fn body(served: Served) -> Vec<u8> {
    axum::body::to_bytes(served.body, usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

fn kind(e: &ApiError) -> sloppod_base::api_error::ErrorKind {
    e.kind
}

#[test]
fn a_raster_image_is_typed_by_its_bytes_and_anything_else_by_its_name() {
    assert_eq!(content_type("x.bin", PNG), "image/png");
    assert_eq!(content_type("a.jpg", b"\xff\xd8\xff\xe0"), "image/jpeg");
    assert_eq!(content_type("a", b"GIF89a"), "image/gif");
    assert_eq!(content_type("a", b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
    // A WAV is RIFF too.
    assert_eq!(
        content_type("a.wav", b"RIFF\0\0\0\0WAVEfmt "),
        "application/octet-stream"
    );
    // Named as an image, but not one.
    assert_eq!(
        content_type("fake.png", b"<svg/>"),
        "application/octet-stream"
    );
    assert_eq!(content_type("chart.SVG", b"<svg/>"), "image/svg+xml");
    assert_eq!(
        content_type("notes.txt", b"hi"),
        "text/plain; charset=utf-8"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn showing_a_file_records_it_once_per_path_and_keeps_a_copy(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let answer = s
        .shown
        .show(&s.session, "out.png", Some("The chart"))
        .await
        .unwrap();
    assert!(answer.starts_with("Shown (shown "), "{answer}");
    let id = shown_id(&answer);
    let key = BlobKey::shown(s.session.id, id);
    assert_eq!(s.blobs.get(&key).await.unwrap().unwrap(), PNG);

    // The same path again, by its absolute name: the same record, its title kept, its copy the file's latest.
    s.pods.write("work/out.png", b"\x89PNG\r\n\x1a\nnewer", 2);
    let again = s
        .shown
        .show(&s.session, "/workspace/work/out.png", None)
        .await
        .unwrap();
    assert_eq!(shown_id(&again), id);
    let listed = s.shown.list("dev", s.session.id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title.as_deref(), Some("The chart"));
    assert_eq!(listed[0].name, "out.png");
    assert_eq!(listed[0].path, "work/out.png");
    assert_eq!(listed[0].content_type, "image/png");
    assert!(listed[0].kept);
    assert_eq!(
        s.blobs.get(&key).await.unwrap().unwrap(),
        b"\x89PNG\r\n\x1a\nnewer"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn showing_what_isnt_a_file_in_the_workspace_is_refused(pool: PgPool) {
    let s = setup(&pool).await;
    let missing = s.shown.show(&s.session, "nope.png", None).await;
    assert_eq!(missing.unwrap_err(), "work/nope.png doesn't exist");
    let dir = s.shown.show(&s.session, "dir", None).await;
    assert_eq!(dir.unwrap_err(), "work/dir is a directory");
    assert!(
        s.shown
            .show(&s.session, "../etc/passwd", None)
            .await
            .is_err()
    );
    assert!(s.shown.show(&s.session, "/etc/passwd", None).await.is_err());
    assert!(s.shown.list("dev", s.session.id).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_image_is_served_inline_with_headers_that_keep_it_inert(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());

    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert!(served.copy_of.is_none());
    let response = respond(served, Serve::Inline);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        headers[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox"
    );
    assert_eq!(headers[header::CONTENT_DISPOSITION], "inline");
    assert!(headers.get(COPY_HEADER).is_none());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], PNG);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn any_other_kind_is_only_a_download(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods
        .write("work/page one.html", b"<script>alert(1)</script>", 1);
    let id = shown_id(
        &s.shown
            .show(&s.session, "page one.html", None)
            .await
            .unwrap(),
    );
    let inline = s.shown.open("dev", s.session.id, id, Serve::Inline).await;
    assert_eq!(
        kind(&inline.err().unwrap()),
        sloppod_base::api_error::ErrorKind::UnsupportedType
    );
    assert_eq!(
        sloppod_base::api_error::ErrorKind::UnsupportedType
            .status()
            .as_u16(),
        415
    );

    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Download)
        .await
        .unwrap();
    let response = respond(served, Serve::Download);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"page_one.html\"; filename*=UTF-8''page%20one.html"
    );
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        headers[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_the_owner_reaches_a_session_s_shown_files(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    let other = s
        .shown
        .open("mallory", s.session.id, id, Serve::Inline)
        .await;
    assert_eq!(
        kind(&other.err().unwrap()),
        sloppod_base::api_error::ErrorKind::NotFound
    );
    let listed = s.shown.list("mallory", s.session.id).await;
    assert_eq!(
        kind(&listed.err().unwrap()),
        sloppod_base::api_error::ErrorKind::NotFound
    );
    // Another session of the owner's doesn't reach it by its id either.
    let elsewhere = sloppod_db::test_util::session(&pool, "dev").await;
    let wrong = s.shown.open("dev", elsewhere, id, Serve::Inline).await;
    assert_eq!(
        kind(&wrong.err().unwrap()),
        sloppod_base::api_error::ErrorKind::NotFound
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn while_the_pod_is_down_the_copy_is_served_as_of_its_read(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    let read_at = s.shown.list("dev", s.session.id).await.unwrap()[0]
        .read_at
        .clone();

    s.pods.down.store(true, Ordering::SeqCst);
    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    let copy_of = served.copy_of.expect("a copy");
    assert_eq!(copy_of.to_rfc3339(), read_at);
    let response = respond(served, Serve::Inline);
    assert_eq!(response.headers()[COPY_HEADER], read_at.as_str());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], PNG);
    // Served from its copy because the pod is down, which the UI knows of itself: it isn't gone.
    assert!(!s.shown.list("dev", s.session.id).await.unwrap()[0].gone);

    // With its copy gone (a lifecycle rule, a lost bucket), there's nothing to serve until the session runs.
    s.blobs
        .delete(&BlobKey::shown(s.session.id, id))
        .await
        .unwrap();
    let gone = s.shown.open("dev", s.session.id, id, Serve::Inline).await;
    let e = gone.err().unwrap();
    assert_eq!(kind(&e), sloppod_base::api_error::ErrorKind::Unavailable);
    assert!(
        e.message.contains("only while its session runs"),
        "{}",
        e.message
    );
    assert!(!s.shown.list("dev", s.session.id).await.unwrap()[0].kept);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_file_gone_from_a_running_pod_is_served_from_its_copy_and_listed_as_gone(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    let read_at = s.shown.list("dev", s.session.id).await.unwrap()[0]
        .read_at
        .clone();
    assert!(!s.shown.list("dev", s.session.id).await.unwrap()[0].gone);

    s.pods.files.lock().unwrap().remove("work/out.png");
    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert_eq!(served.copy_of.expect("a copy").to_rfc3339(), read_at);
    assert_eq!(body(served).await, PNG);
    let listed = &s.shown.list("dev", s.session.id).await.unwrap()[0];
    assert!(listed.gone);
    assert_eq!(listed.read_at, read_at);

    // Back in the workspace, the next read finds it.
    s.pods.write("work/out.png", PNG, 2);
    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert!(served.copy_of.is_none());
    assert!(!s.shown.list("dev", s.session.id).await.unwrap()[0].gone);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_read_while_up_says_what_copy_it_has_and_reads_whole_when_that_s_gone(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    let stamp = FileStamp {
        size: PNG.len() as u64,
        mtime: 1,
    };

    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert_eq!(body(served).await, PNG);
    assert_eq!(s.pods.asked.lock().unwrap().last(), Some(&Some(stamp)));

    // The pod says unchanged, but the copy is gone: it's read again whole.
    s.blobs
        .delete(&BlobKey::shown(s.session.id, id))
        .await
        .unwrap();
    let served = s
        .shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert_eq!(body(served).await, PNG);
    assert_eq!(
        s.pods
            .asked
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(2)
            .collect::<Vec<_>>(),
        [&None, &Some(stamp)]
    );
    assert!(
        s.blobs
            .get(&BlobKey::shown(s.session.id, id))
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_file_too_large_to_keep_is_served_only_live(pool: PgPool) {
    let s = setup(&pool).await;
    let shown = s.shown.clone().with_limits(Limits {
        copy: 16,
        session: 100,
    });
    let big = [PNG, &[0u8; 40][..]].concat();
    s.pods.write("work/big.png", &big, 1);
    let answer = shown.show(&s.session, "big.png", None).await.unwrap();
    assert!(answer.contains("over 25 MB"), "{answer}");
    let id = shown_id(&answer);
    assert!(!shown.list("dev", s.session.id).await.unwrap()[0].kept);
    assert!(
        s.blobs
            .get(&BlobKey::shown(s.session.id, id))
            .await
            .unwrap()
            .is_none()
    );

    let served = shown
        .open("dev", s.session.id, id, Serve::Inline)
        .await
        .unwrap();
    assert_eq!(served.content_type, "image/png");
    assert_eq!(body(served).await, big);

    s.pods.down.store(true, Ordering::SeqCst);
    let down = shown.open("dev", s.session.id, id, Serve::Download).await;
    assert_eq!(
        kind(&down.err().unwrap()),
        sloppod_base::api_error::ErrorKind::Unavailable
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_s_copies_past_its_cap_go_least_recently_opened_first(pool: PgPool) {
    let s = setup(&pool).await;
    let shown = s.shown.clone().with_limits(Limits {
        copy: 100,
        session: 100,
    });
    let file = |n: u8| [PNG, &[n; 2]].concat();
    let mut ids = Vec::new();
    // Three of 38 bytes: 114, past the cap of 100 once the third is kept.
    for n in 0..2 {
        s.pods.write(&format!("work/{n}.png"), &file(n), 1);
        ids.push(shown_id(
            &shown
                .show(&s.session, &format!("{n}.png"), None)
                .await
                .unwrap(),
        ));
    }
    // The first is opened again, so the second is now the one opened least recently.
    shown
        .open("dev", s.session.id, ids[0], Serve::Inline)
        .await
        .unwrap();
    s.pods.write("work/2.png", &file(2), 1);
    ids.push(shown_id(
        &shown.show(&s.session, "2.png", None).await.unwrap(),
    ));

    let kept = |id: Uuid| {
        let blobs = s.blobs.clone();
        let session = s.session.id;
        async move {
            blobs
                .get(&BlobKey::shown(session, id))
                .await
                .unwrap()
                .is_some()
        }
    };
    assert!(kept(ids[0]).await);
    assert!(!kept(ids[1]).await);
    assert!(kept(ids[2]).await);
    let listed = shown.list("dev", s.session.id).await.unwrap();
    let flags: Vec<bool> = listed.iter().map(|f| f.kept).collect();
    assert_eq!(flags, [true, false, true]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_retracted_file_is_gone_from_every_route_and_its_path_shows_anew(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());

    // Not another session's, nor an id that names nothing.
    let other = sloppod_db::test_util::session(&pool, "dev").await;
    assert_eq!(
        s.shown.retract(other, id, "wrong").await.unwrap_err(),
        "no such shown item of yours"
    );
    assert_eq!(
        s.shown
            .retract(s.session.id, Uuid::new_v4(), "wrong")
            .await
            .unwrap_err(),
        "no such shown item of yours"
    );

    s.shown
        .retract(s.session.id, id, "The wrong chart")
        .await
        .unwrap();
    assert!(
        s.blobs
            .get(&BlobKey::shown(s.session.id, id))
            .await
            .unwrap()
            .is_none()
    );
    for serve in [Serve::Inline, Serve::Download] {
        let e = s
            .shown
            .open("dev", s.session.id, id, serve)
            .await
            .err()
            .unwrap();
        assert_eq!(kind(&e), sloppod_base::api_error::ErrorKind::Gone);
        assert_eq!(e.status().as_u16(), 410);
    }
    assert_eq!(
        s.shown
            .retract(s.session.id, id, "again")
            .await
            .unwrap_err(),
        "it's retracted already"
    );
    let listed = s.shown.list("dev", s.session.id).await.unwrap();
    assert_eq!(
        listed[0].retraction_reason.as_deref(),
        Some("The wrong chart")
    );
    assert!(listed[0].retracted_at.is_some());
    assert!(!listed[0].kept);

    let again = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    assert_ne!(again, id);
    assert_eq!(s.shown.list("dev", s.session.id).await.unwrap().len(), 2);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_sweep_removes_copies_whose_record_has_gone(pool: PgPool) {
    let s = setup(&pool).await;
    s.pods.write("work/out.png", PNG, 1);
    let id = shown_id(&s.shown.show(&s.session, "out.png", None).await.unwrap());
    let orphan = BlobKey::shown(s.session.id, Uuid::new_v4());
    s.blobs.put(&orphan, b"left".to_vec()).await.unwrap();
    let stray = BlobKey::parse("shown/not-a-session/x").unwrap();
    s.blobs.put(&stray, b"x".to_vec()).await.unwrap();

    assert_eq!(s.shown.sweep().await.unwrap(), 1);
    assert!(s.blobs.get(&orphan).await.unwrap().is_none());
    assert!(
        s.blobs
            .get(&BlobKey::shown(s.session.id, id))
            .await
            .unwrap()
            .is_some()
    );
    assert!(s.blobs.get(&stray).await.unwrap().is_some());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_port_is_shown_only_with_previews_on_and_something_listening(pool: PgPool) {
    let s = setup(&pool).await;
    let off = s.shown.show_port(s.session.id, 5173, None).await;
    assert!(off.unwrap_err().contains("previews are off"));

    let shown = s.shown.clone().with_previews(true);
    let closed = shown.show_port(s.session.id, 5173, None).await;
    assert!(
        closed
            .unwrap_err()
            .contains("nothing is listening on port 5173")
    );
    assert!(
        shown
            .list_all("dev", s.session.id)
            .await
            .unwrap()
            .is_empty()
    );

    s.pods.listening.lock().unwrap().push(5173);
    let first = shown_id(
        &shown
            .show_port(s.session.id, 5173, Some("Dev server"))
            .await
            .unwrap(),
    );
    // Shown again: the same record, its title kept when none is given.
    let again = shown_id(&shown.show_port(s.session.id, 5173, None).await.unwrap());
    assert_eq!(first, again);
    let listed = shown.list_all("dev", s.session.id).await.unwrap();
    let [api::Shown::Port(port)] = listed.as_slice() else {
        panic!("one port: {listed:?}");
    };
    assert_eq!((port.id, port.port), (first, 5173));
    assert_eq!(port.title.as_deref(), Some("Dev server"));
    assert!(shown.list_all("mallory", s.session.id).await.is_err());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn retracting_a_port_keeps_its_record_and_showing_it_again_makes_a_new_one(pool: PgPool) {
    let s = setup(&pool).await;
    let shown = s.shown.clone().with_previews(true);
    s.pods.listening.lock().unwrap().push(8000);
    s.pods.write("work/chart.png", PNG, 1);
    let file = shown_id(&shown.show(&s.session, "chart.png", None).await.unwrap());
    let port = shown_id(&shown.show_port(s.session.id, 8000, None).await.unwrap());

    let answer = shown
        .retract(s.session.id, port, "server stopped")
        .await
        .unwrap();
    assert!(answer.contains("leaves the session's header"), "{answer}");
    assert_eq!(
        shown
            .retract(s.session.id, port, "again")
            .await
            .unwrap_err(),
        "it's retracted already"
    );
    assert_eq!(
        shown
            .retract(Uuid::new_v4(), port, "not mine")
            .await
            .unwrap_err(),
        "no such shown item of yours"
    );
    let again = shown_id(&shown.show_port(s.session.id, 8000, None).await.unwrap());
    assert_ne!(again, port);

    // Oldest first, files and ports together.
    let listed = shown.list_all("dev", s.session.id).await.unwrap();
    let ids: Vec<(Uuid, bool)> = listed
        .iter()
        .map(|item| match item {
            api::Shown::File(f) => (f.id, f.retracted_at.is_some()),
            api::Shown::Port(p) => (p.id, p.retracted_at.is_some()),
        })
        .collect();
    assert_eq!(ids, vec![(file, false), (port, true), (again, false)]);
}

#[test]
fn the_files_host_shows_what_a_browser_renders_and_sends_the_rest_as_attachments() {
    assert_eq!(pane_type("image/png"), Some("image/png"));
    assert_eq!(pane_type("image/svg+xml"), Some("image/svg+xml"));
    assert_eq!(pane_type("text/html"), Some("text/html"));
    assert_eq!(pane_type("text/css"), Some("text/css"));
    assert_eq!(pane_type("application/pdf"), Some("application/pdf"));
    assert_eq!(
        pane_type("text/markdown"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(pane_type("text/csv"), Some("text/plain; charset=utf-8"));
    assert_eq!(pane_type("application/zip"), None);
    assert_eq!(pane_type("application/octet-stream"), None);
}
