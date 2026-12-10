use axum::http::StatusCode;
use serde_json::json;
use sloppod_contracts::blob::Memory;
use sloppod_db::test_util::session;
use sloppod_db::uploads::stored;
use sloppod_protocol::link::{MAX_UPLOAD_NAME, is_upload_file_name};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::db;

fn link(id: Uuid) -> Value {
    json!({"type": "resource_link", "name": "", "uri": "", "_meta": {"sloppod": {"upload": id}}})
}

fn status(e: UploadError) -> StatusCode {
    e.into_response().status()
}

async fn keep(
    db: &PgPool,
    blobs: &Memory,
    owner: &str,
    session: Option<Uuid>,
    name: &str,
    data: &[u8],
) -> Upload {
    create(db, blobs, owner, session, name, "text/plain", data.to_vec())
        .await
        .unwrap()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_the_owner_uploads_to_a_session_or_links_its_files(db: PgPool) {
    let blobs = Memory::default();
    let alices = session(&db, "alice").await;
    let refused = check_session(&db, "bob", alices).await.unwrap_err();
    assert_eq!(status(refused), StatusCode::NOT_FOUND);
    let missing = check_session(&db, "alice", Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(status(missing), StatusCode::NOT_FOUND);
    check_session(&db, "alice", alices).await.unwrap();

    let upload = keep(&db, &blobs, "alice", Some(alices), "x.txt", b"hi").await;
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
    let draft = create(
        &db,
        &blobs,
        "alice",
        None,
        "y.txt",
        "text/plain",
        b"hi".to_vec(),
    )
    .await
    .unwrap();
    assert!(for_new_session(&db, "bob", &[draft.id]).await.is_err());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_file_over_the_cap_is_refused_with_413(db: PgPool) {
    let blobs = Memory::default();
    let id = session(&db, "alice").await;
    let big = vec![0u8; MAX_BYTES + 1];
    let e = create(&db, &blobs, "alice", Some(id), "big.bin", "", big.clone())
        .await
        .unwrap_err();
    assert_eq!(status(e), StatusCode::PAYLOAD_TOO_LARGE);
    // Refused from the body, before all of it is read, with the API's error body.
    let response = read_body(Body::from(big))
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["message"], "a file can be at most 25 MB");
    let at_cap = vec![0u8; MAX_BYTES];
    assert_eq!(
        read_body(Body::from(at_cap.clone()))
            .await
            .ok()
            .unwrap()
            .len(),
        MAX_BYTES
    );
    let full = create(&db, &blobs, "alice", Some(id), "full.bin", "", at_cap)
        .await
        .unwrap();
    // Nothing of the refused one is kept; all of the one at the cap is.
    let kept = blobs.list(&BlobKey::uploads()).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].key, BlobKey::upload(full.id));
    assert_eq!(kept[0].size, MAX_BYTES as u64);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_files_name_is_made_safe_and_unique_in_the_uploads_directory(db: PgPool) {
    let blobs = Memory::default();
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
        let upload = keep(&db, &blobs, "alice", Some(id), name, b"x").await;
        let file_name = upload
            .path
            .strip_prefix(&format!("{}/", dir()))
            .unwrap_or_else(|| panic!("{name:?} went to {}", upload.path));
        assert!(
            is_upload_file_name(file_name),
            "{name:?} became {file_name:?}"
        );
        assert!(file_name.len() <= MAX_UPLOAD_NAME);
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
    let again = keep(&db, &blobs, "alice", Some(id), "a/b", b"x").await;
    assert_eq!(again.path, "/workspace/home/uploads/a_b-2");
    // Another session's names are its own.
    let other = session(&db, "alice").await;
    let theirs = keep(&db, &blobs, "alice", Some(other), "x", b"x").await;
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
    let upload = create(
        &db,
        &Memory::default(),
        "alice",
        Some(id),
        "a.pdf",
        "application/pdf",
        b"%PDF".to_vec(),
    )
    .await
    .unwrap();
    assert_eq!(upload.mime_type, "application/pdf");
    assert_eq!(upload.size, 4);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_prompt_links_a_file_by_its_id_and_its_content_is_in_the_blob_store(db: PgPool) {
    let blobs = Memory::default();
    let id = session(&db, "alice").await;
    let upload = keep(&db, &blobs, "alice", Some(id), "notes.txt", b"hello").await;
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
    assert_eq!(
        blobs.get(&BlobKey::upload(upload.id)).await.unwrap(),
        Some(b"hello".to_vec())
    );
    let kept = stored(&db, id, upload.id).await.unwrap().unwrap();
    assert!(!kept.written);
    sloppod_db::uploads::written(&db, upload.id, "/workspace/home/uploads/notes-2.txt")
        .await
        .unwrap();
    let kept = stored(&db, id, upload.id).await.unwrap().unwrap();
    assert!(kept.written);
    assert_eq!(kept.path, "/workspace/home/uploads/notes-2.txt");

    // Unknown ids, and too many files for one message, are refused.
    let mut unknown = vec![link(Uuid::new_v4())];
    assert!(matches!(
        resolve(&db, "alice", id, &mut unknown).await,
        Err(UploadError::Unknown(_))
    ));
    for malformed in [json!("not-an-id"), json!(7)] {
        let mut blocks =
            vec![json!({"type": "resource_link", "_meta": {"sloppod": {"upload": malformed}}})];
        assert!(matches!(
            resolve(&db, "alice", id, &mut blocks).await,
            Err(UploadError::NotAnId)
        ));
    }
    let mut many = Vec::new();
    for n in 0..=MAX_PER_MESSAGE {
        let upload = keep(&db, &blobs, "alice", Some(id), &format!("{n}.txt"), b"x").await;
        many.push(link(upload.id));
    }
    let e = resolve(&db, "alice", id, &mut many).await.unwrap_err();
    assert_eq!(status(e), StatusCode::BAD_REQUEST);
    many.pop();
    resolve(&db, "alice", id, &mut many).await.unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_sessions_files_become_its_own(db: PgPool) {
    let blobs = Memory::default();
    let draft = keep(&db, &blobs, "alice", None, "plan.md", b"# Plan").await;
    let blocks = for_new_session(&db, "alice", &[draft.id]).await.unwrap();
    assert_eq!(blocks[0]["uri"], "file:///workspace/home/uploads/plan.md");
    let too_many: Vec<Uuid> = (0..=MAX_PER_MESSAGE).map(|_| draft.id).collect();
    assert!(matches!(
        for_new_session(&db, "alice", &too_many).await,
        Err(UploadError::TooMany)
    ));
    let id = session(&db, "alice").await;
    // Twice in one message is still the one file.
    assert!(
        sloppod_db::uploads::attach(&db, "alice", id, &[draft.id, draft.id])
            .await
            .unwrap()
    );
    // A second session started from it can't have it too, and what else it brought stays waiting for a retry.
    let second = session(&db, "alice").await;
    let other = keep(&db, &blobs, "alice", None, "notes.md", b"n").await;
    assert!(
        !sloppod_db::uploads::attach(&db, "alice", second, &[other.id, draft.id])
            .await
            .unwrap()
    );
    assert!(for_new_session(&db, "alice", &[other.id]).await.is_ok());
    assert!(stored(&db, id, draft.id).await.unwrap().is_some());
    // It's not waiting for a new session any more.
    assert!(for_new_session(&db, "alice", &[draft.id]).await.is_err());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_sweep_forgets_files_nothing_waits_to_deliver_and_content_no_record_needs(db: PgPool) {
    let blobs = Memory::default();
    let id = session(&db, "alice").await;
    let queued = keep(&db, &blobs, "alice", Some(id), "a", b"x").await;
    let unlinked = keep(&db, &blobs, "alice", Some(id), "b", b"x").await;
    let fresh = keep(&db, &blobs, "alice", Some(id), "c", b"x").await;
    let written = keep(&db, &blobs, "alice", Some(id), "d", b"x").await;
    let dropped = keep(&db, &blobs, "alice", Some(id), "e", b"x").await;
    let first = keep(&db, &blobs, "alice", Some(id), "f", b"x").await;
    let mut links = [
        link(queued.id),
        link(written.id),
        link(dropped.id),
        link(first.id),
    ];
    resolve(&db, "alice", id, &mut links).await.unwrap();
    sloppod_db::uploads::written(&db, written.id, &written.path)
        .await
        .unwrap();
    // One waits in the session's queue and one in its first message; the prompt that linked `dropped` is gone.
    sqlx::query("insert into session_queues (session_id, messages) values ($1, $2)")
        .bind(id)
        .bind(json!([{"id": null, "blocks": [links[0]]}]))
        .execute(&db)
        .await
        .unwrap();
    db::set_pending_images(&db, id, &[links[3].clone()])
        .await
        .unwrap();
    // Content whose record went with its session.
    let orphan = Uuid::new_v4();
    blobs
        .put(&BlobKey::upload(orphan), b"x".to_vec())
        .await
        .unwrap();
    sqlx::query(
        "update uploads set created_at = now() - interval '25 hours', \
         referenced_at = referenced_at - interval '25 hours' where id <> $1",
    )
    .bind(fresh.id)
    .execute(&db)
    .await
    .unwrap();
    sweep(&db, &blobs).await;
    for (upload, kept) in [
        (&queued, true),
        (&unlinked, false),
        (&fresh, true),
        (&written, true),
        (&dropped, false),
        (&first, true),
    ] {
        assert_eq!(
            stored(&db, id, upload.id).await.unwrap().is_some(),
            kept,
            "{}",
            upload.name
        );
    }
    let kept: Vec<BlobKey> = blobs
        .list(&BlobKey::uploads())
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    let mut expected = vec![
        BlobKey::upload(queued.id),
        BlobKey::upload(fresh.id),
        BlobKey::upload(first.id),
    ];
    expected.sort();
    assert_eq!(kept, expected);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_long_name_taken_already_is_numbered_within_the_cap(db: PgPool) {
    let blobs = Memory::default();
    let id = session(&db, "alice").await;
    let long = format!("{}.pdf", "r".repeat(300));
    let mut names = Vec::new();
    for _ in 0..3 {
        let upload = keep(&db, &blobs, "alice", Some(id), &long, b"x").await;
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

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_purged_sessions_files_go_though_its_first_message_still_links_them(db: PgPool) {
    let blobs = Memory::default();
    let id = session(&db, "alice").await;
    let first = keep(&db, &blobs, "alice", Some(id), "f", b"x").await;
    let mut links = [link(first.id)];
    resolve(&db, "alice", id, &mut links).await.unwrap();
    db::set_pending_images(&db, id, &links).await.unwrap();
    sweep(&db, &blobs).await;
    assert!(stored(&db, id, first.id).await.unwrap().is_some());
    // Deleted, and purged once its restore window is over: the row stays, so nothing cascades.
    db::finish_purge(&db, id).await.unwrap();
    sweep(&db, &blobs).await;
    assert!(stored(&db, id, first.id).await.unwrap().is_none());
    assert!(blobs.list(&BlobKey::uploads()).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_start_refused_after_claiming_files_gives_them_back(db: PgPool) {
    let blobs = Memory::default();
    let draft = keep(&db, &blobs, "alice", None, "plan.md", b"# Plan").await;
    let id = session(&db, "alice").await;
    assert!(
        sloppod_db::uploads::attach(&db, "alice", id, &[draft.id])
            .await
            .unwrap()
    );
    sloppod_db::uploads::detach(&db, id).await.unwrap();
    assert!(for_new_session(&db, "alice", &[draft.id]).await.is_ok());
}
