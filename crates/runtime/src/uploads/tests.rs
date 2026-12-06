use axum::http::StatusCode;
use serde_json::json;
use sloppod_protocol::api::{ReviewPolicy, SessionKind};
use sloppod_protocol::link::{MAX_UPLOAD_NAME, is_upload_file_name};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::db::{self, NewSessionRow};

async fn session(db: &PgPool, owner: &str) -> Uuid {
    let id = Uuid::now_v7();
    db::insert_session(
        db,
        NewSessionRow {
            id,
            owner,
            title: "test",
            custom_title: false,
            pending_prompt: "",
            agent: "claude-code",
            kind: SessionKind::Work,
            review: ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &[],
        },
    )
    .await
    .unwrap();
    id
}

fn link(id: Uuid) -> Value {
    json!({"type": "resource_link", "name": "", "uri": "", "_meta": {"sloppod": {"upload": id}}})
}

fn status(e: UploadError) -> StatusCode {
    e.into_api().0
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_the_owner_uploads_to_a_session_or_links_its_files(db: PgPool) {
    let alices = session(&db, "alice").await;
    let refused = create(&db, "bob", Some(alices), "x.txt", "text/plain", b"hi").await;
    assert_eq!(status(refused.unwrap_err()), StatusCode::NOT_FOUND);
    let missing = create(
        &db,
        "alice",
        Some(Uuid::new_v4()),
        "x.txt",
        "text/plain",
        b"hi",
    )
    .await;
    assert_eq!(status(missing.unwrap_err()), StatusCode::NOT_FOUND);

    let upload = create(&db, "alice", Some(alices), "x.txt", "text/plain", b"hi")
        .await
        .unwrap();
    // Bob can't link Alice's file, not even from a session of his own.
    let bobs = session(&db, "bob").await;
    let mut blocks = vec![link(upload.id)];
    let e = resolve(&db, "bob", alices, &mut blocks).await.unwrap_err();
    assert_eq!(status(e), StatusCode::BAD_REQUEST);
    assert!(resolve(&db, "bob", bobs, &mut blocks).await.is_err());
    // Nor can Alice from another session than the one it's uploaded to.
    let other = session(&db, "alice").await;
    assert!(resolve(&db, "alice", other, &mut blocks).await.is_err());
    // A file waiting for a new session is its uploader's.
    let draft = create(&db, "alice", None, "y.txt", "text/plain", b"hi")
        .await
        .unwrap();
    assert!(for_new_session(&db, "bob", &[draft.id]).await.is_err());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_file_over_the_cap_is_refused_with_413(db: PgPool) {
    let id = session(&db, "alice").await;
    let big = vec![0u8; MAX_BYTES + 1];
    let e = create(
        &db,
        "alice",
        Some(id),
        "big.bin",
        "application/octet-stream",
        &big,
    )
    .await
    .unwrap_err();
    assert_eq!(status(e), StatusCode::PAYLOAD_TOO_LARGE);
    // Refused from the body, before all of it is read.
    let ApiError(code, message) = read_body(Body::from(big)).await.unwrap_err();
    assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(message, "a file can be at most 25 MB");
    let at_cap = vec![0u8; MAX_BYTES];
    assert_eq!(
        read_body(Body::from(at_cap)).await.ok().unwrap().len(),
        MAX_BYTES
    );
    assert!(
        create(
            &db,
            "alice",
            Some(id),
            "full.bin",
            "",
            &vec![0u8; MAX_BYTES]
        )
        .await
        .is_ok()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_files_name_is_made_safe_and_unique_in_the_uploads_directory(db: PgPool) {
    let id = session(&db, "alice").await;
    let long = format!("{}.txt", "n".repeat(1000));
    let names = [
        "../../x",
        "a/b",
        "..",
        "evil\0name",
        "/etc/passwd",
        "..\\..\\win.ini",
        long.as_str(),
        "x",
    ];
    let mut paths = Vec::new();
    for name in names {
        let upload = create(&db, "alice", Some(id), name, "text/plain", b"x")
            .await
            .unwrap();
        let file_name = upload
            .path
            .strip_prefix(&format!("{}/", dir()))
            .unwrap_or_else(|| panic!("{name:?} went to {}", upload.path));
        assert!(
            is_upload_file_name(file_name),
            "{name:?} became {file_name:?}"
        );
        assert!(file_name.len() <= MAX_UPLOAD_NAME + 4);
        assert!(!upload.name.contains('\0'), "shown as {:?}", upload.name);
        paths.push(upload.path);
    }
    assert_eq!(paths[0], "/workspace/home/uploads/x");
    assert_eq!(paths[1], "/workspace/home/uploads/a_b");
    assert_eq!(paths[2], "/workspace/home/uploads/file");
    assert_eq!(paths[3], "/workspace/home/uploads/evil_name");
    assert_eq!(paths[4], "/workspace/home/uploads/etc_passwd");
    // A name the session has already is made unique.
    assert_eq!(paths[7], "/workspace/home/uploads/x-2");
    let again = create(&db, "alice", Some(id), "a/b", "text/plain", b"x")
        .await
        .unwrap();
    assert_eq!(again.path, "/workspace/home/uploads/a_b-2");
    // Another session's names are its own.
    let other = session(&db, "alice").await;
    let theirs = create(&db, "alice", Some(other), "x", "text/plain", b"x")
        .await
        .unwrap();
    assert_eq!(theirs.path, "/workspace/home/uploads/x");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_type_that_isnt_one_is_sent_as_bytes(db: PgPool) {
    let mut headers = HeaderMap::new();
    assert_eq!(mime_type(&headers), "application/octet-stream");
    headers.insert(
        header::CONTENT_TYPE,
        "text/csv; charset=utf-8".parse().unwrap(),
    );
    assert_eq!(mime_type(&headers), "text/csv");
    headers.insert(header::CONTENT_TYPE, "text/<script>".parse().unwrap());
    assert_eq!(mime_type(&headers), "application/octet-stream");
    let id = session(&db, "alice").await;
    let upload = create(&db, "alice", Some(id), "a.pdf", "application/pdf", b"%PDF")
        .await
        .unwrap();
    assert_eq!(upload.mime_type, "application/pdf");
    assert_eq!(upload.size, 4);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_prompt_links_a_file_by_its_id(db: PgPool) {
    let id = session(&db, "alice").await;
    let upload = create(&db, "alice", Some(id), "notes.txt", "text/plain", b"hello")
        .await
        .unwrap();
    let mut blocks = vec![
        json!({"type": "text", "text": "Read this"}),
        json!({"type": "resource_link", "name": "spoofed", "uri": "file:///etc/shadow", "size": 1,
               "_meta": {"sloppod": {"upload": upload.id}}}),
    ];
    resolve(&db, "alice", id, &mut blocks).await.unwrap();
    assert_eq!(blocks[0]["text"], "Read this");
    assert_eq!(
        blocks[1],
        json!({
            "type": "resource_link",
            "uri": "file:///workspace/home/uploads/notes.txt",
            "name": "notes.txt",
            "mimeType": "text/plain",
            "size": 5,
            "_meta": {"sloppod": {"upload": upload.id}},
        })
    );
    // What delivery reads: its content, until it's written.
    let kept = stored(&db, id, upload.id).await.unwrap().unwrap();
    assert_eq!(kept.data.as_deref(), Some(&b"hello"[..]));
    written(&db, upload.id, "/workspace/home/uploads/notes-2.txt")
        .await
        .unwrap();
    let kept = stored(&db, id, upload.id).await.unwrap().unwrap();
    assert_eq!(kept.data, None);
    assert_eq!(kept.path, "/workspace/home/uploads/notes-2.txt");

    // Unknown ids, and too many files for one message, are refused.
    let mut unknown = vec![link(Uuid::new_v4())];
    assert!(matches!(
        resolve(&db, "alice", id, &mut unknown).await,
        Err(UploadError::Unknown(_))
    ));
    let mut many = Vec::new();
    for n in 0..=MAX_PER_MESSAGE {
        let upload = create(
            &db,
            "alice",
            Some(id),
            &format!("{n}.txt"),
            "text/plain",
            b"x",
        )
        .await
        .unwrap();
        many.push(link(upload.id));
    }
    let e = resolve(&db, "alice", id, &mut many).await.unwrap_err();
    assert_eq!(status(e), StatusCode::BAD_REQUEST);
    many.pop();
    resolve(&db, "alice", id, &mut many).await.unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_sessions_files_become_its_own(db: PgPool) {
    let draft = create(&db, "alice", None, "plan.md", "text/markdown", b"# Plan")
        .await
        .unwrap();
    let blocks = for_new_session(&db, "alice", &[draft.id]).await.unwrap();
    assert_eq!(blocks[0]["uri"], "file:///workspace/home/uploads/plan.md");
    let too_many: Vec<Uuid> = (0..=MAX_PER_MESSAGE).map(|_| draft.id).collect();
    assert!(matches!(
        for_new_session(&db, "alice", &too_many).await,
        Err(UploadError::TooMany)
    ));
    let id = session(&db, "alice").await;
    attach(&db, "alice", id, &[draft.id]).await.unwrap();
    assert!(stored(&db, id, draft.id).await.unwrap().is_some());
    // It's not waiting for a new session any more.
    assert!(for_new_session(&db, "alice", &[draft.id]).await.is_err());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_file_no_prompt_links_within_a_day_is_swept(db: PgPool) {
    let id = session(&db, "alice").await;
    let linked = create(&db, "alice", Some(id), "a", "text/plain", b"x")
        .await
        .unwrap();
    let unlinked = create(&db, "alice", Some(id), "b", "text/plain", b"x")
        .await
        .unwrap();
    let fresh = create(&db, "alice", Some(id), "c", "text/plain", b"x")
        .await
        .unwrap();
    resolve(&db, "alice", id, &mut [link(linked.id)])
        .await
        .unwrap();
    sqlx::query("update uploads set created_at = now() - interval '25 hours' where id <> $1")
        .bind(fresh.id)
        .execute(&db)
        .await
        .unwrap();
    sweep(&db).await;
    assert!(stored(&db, id, linked.id).await.unwrap().is_some());
    assert!(stored(&db, id, unlinked.id).await.unwrap().is_none());
    assert!(stored(&db, id, fresh.id).await.unwrap().is_some());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_long_name_taken_already_is_numbered_within_the_cap(db: PgPool) {
    let id = session(&db, "alice").await;
    let long = format!("{}.pdf", "r".repeat(300));
    let mut names = Vec::new();
    for _ in 0..3 {
        let upload = create(&db, "alice", Some(id), &long, "application/pdf", b"x")
            .await
            .unwrap();
        let name = upload.path.rsplit('/').next().unwrap().to_owned();
        // What the supervisor checks before it writes.
        assert!(is_upload_file_name(&name), "{name}");
        assert!(name.len() <= MAX_UPLOAD_NAME, "{name}");
        names.push(name);
    }
    assert!(
        names[1].ends_with("-2.pdf") && names[2].ends_with("-3.pdf"),
        "{names:?}"
    );
    assert_ne!(names[0], names[1]);
}
