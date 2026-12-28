//! Tests of the queries against a real Postgres that need the runtime's modules; the rest are `sloppod_db`'s.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sloppod_db::test_util::*;
use sloppod_protocol::api::{Phase, ProposalStatus, SessionKind};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use crate::db;

/// A session's transcript files, whole, with nothing on the blob store yet.
async fn transcript_files(db: &PgPool, session: Uuid) -> Vec<(String, Vec<u8>)> {
    let blobs: Arc<dyn sloppod_contracts::blob::BlobStore> =
        Arc::new(sloppod_contracts::blob::Memory::default());
    crate::transcripts::files(db, &blobs, session)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_last_piece_that_could_not_be_stored_comes_again_whole(db: PgPool) {
    use std::collections::HashMap;

    use crate::link::{resync_after, store_transcript_piece};

    let s = session(&db, "dev").await;
    let mut staging = HashMap::new();
    assert!(
        store_transcript_piece(&db, s, &mut staging, "t.jsonl", 0, b"hello ", None)
            .await
            .unwrap()
    );
    // The last piece before the pod goes away fails to be stored, with nothing after it to show the gap.
    let down = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(db.connect_options().as_ref().clone());
    down.close().await;
    let stored = store_transcript_piece(&down, s, &mut staging, "t.jsonl", 6, b"world", None).await;
    assert!(stored.is_err());
    // So the whole file is asked for again, and the supervisor sends it from the start.
    assert!(resync_after(&stored).is_some_and(|after| !after.is_zero()));
    assert!(
        store_transcript_piece(&db, s, &mut staging, "t.jsonl", 0, b"hello world", None)
            .await
            .unwrap()
    );
    assert_eq!(
        transcript_files(&db, s).await,
        [("t.jsonl".to_owned(), b"hello world".to_vec())]
    );
    // An out-of-step piece is asked for again at once; one stored, not at all.
    assert_eq!(resync_after(&Ok(false)), Some(std::time::Duration::ZERO));
    assert_eq!(resync_after(&Ok(true)), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_transfer_that_keeps_failing_is_retried_once_at_a_time(db: PgPool) {
    use std::collections::HashMap;

    use crate::link::{PendingResyncs, resync_after, store_transcript_piece};

    let s = session(&db, "dev").await;
    let down = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(db.connect_options().as_ref().clone());
    down.close().await;
    let resyncs = PendingResyncs::default();
    let mut staging = HashMap::new();
    // A file sent whole in three pieces while the database is down, twice: once before its retry is sent and once
    // after, from that retry.
    let mut scheduled = 0;
    for round in 0..2 {
        for (offset, piece, replaces) in [
            (0, &b"aaaa"[..], Some(12)),
            (4, &b"bbbb"[..], None),
            (8, &b"cccc"[..], None),
        ] {
            let stored =
                store_transcript_piece(&down, s, &mut staging, "t.jsonl", offset, piece, replaces)
                    .await;
            assert!(resync_after(&stored).is_some_and(|after| !after.is_zero()));
            if resyncs.schedule("t.jsonl") {
                scheduled += 1;
            }
            // Another file has a retry of its own.
            if round == 0 && offset == 0 {
                assert!(resyncs.schedule("other.jsonl"));
            }
        }
        assert_eq!(
            scheduled,
            round + 1,
            "one retry per transfer, not per piece"
        );
        assert!(resyncs.pending("t.jsonl"));
        resyncs.fired("t.jsonl");
    }
    assert!(resyncs.pending("other.jsonl") && !resyncs.pending("t.jsonl"));
}
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_replacement_in_pieces_keeps_the_old_copy_until_it_is_whole(db: PgPool) {
    use std::collections::HashMap;

    use crate::link::store_transcript_piece;

    let s = session(&db, "dev").await;
    sloppod_db::transcripts::replace(&db, s, "t.jsonl", b"old copy")
        .await
        .unwrap();
    let stored = |db: PgPool| async move { transcript_files(&db, s).await };

    // Cut off after the first piece: the old copy is what's restored.
    let mut staging = HashMap::new();
    assert!(
        store_transcript_piece(&db, s, &mut staging, "t.jsonl", 0, b"new ", Some(8))
            .await
            .unwrap()
    );
    assert_eq!(
        stored(db.clone()).await,
        [("t.jsonl".to_owned(), b"old copy".to_vec())]
    );
    assert!(sloppod_db::transcripts::lens(&db, s).await.unwrap().len() == 1);

    // A link that starts over sends it whole again, and the last piece swaps it in.
    let mut staging = HashMap::new();
    for (offset, piece, replaces) in [(0, &b"new "[..], Some(8)), (4, &b"copy"[..], None)] {
        assert!(
            store_transcript_piece(&db, s, &mut staging, "t.jsonl", offset, piece, replaces)
                .await
                .unwrap()
        );
    }
    assert_eq!(
        stored(db.clone()).await,
        [("t.jsonl".to_owned(), b"new copy".to_vec())]
    );
    assert!(staging.is_empty());

    // Appends after it go to the file as usual.
    assert!(
        store_transcript_piece(&db, s, &mut staging, "t.jsonl", 8, b"!", None)
            .await
            .unwrap()
    );
    assert_eq!(
        sloppod_db::transcripts::lens(&db, s).await.unwrap(),
        [("t.jsonl".to_owned(), 9)]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_parent_can_park_its_descendants_at_any_depth(db: PgPool) {
    // `list_sessions` shows a parent its grandchildren, so it can park them (#495).
    let root = session(&db, "alice").await;
    let child = session(&db, "alice").await;
    let grandchild = session(&db, "alice").await;
    let unrelated = session(&db, "alice").await;
    db::set_parent(&db, child, root).await.unwrap();
    db::set_parent(&db, grandchild, child).await.unwrap();
    assert_eq!(
        crate::subsessions::parkable(&db, root, grandchild)
            .await
            .unwrap()
            .id,
        grandchild
    );
    // Not itself, and not a session outside its subtree.
    assert!(crate::subsessions::parkable(&db, root, root).await.is_err());
    assert!(
        crate::subsessions::parkable(&db, root, unrelated)
            .await
            .is_err()
    );
    // A child parks its own child, not its parent.
    assert_eq!(
        crate::subsessions::parkable(&db, child, grandchild)
            .await
            .unwrap()
            .id,
        grandchild
    );
    assert!(
        crate::subsessions::parkable(&db, child, root)
            .await
            .is_err()
    );
    // A deleted one can't be parked.
    db::mark_deleted(&db, grandchild).await.unwrap();
    assert!(
        crate::subsessions::parkable(&db, root, grandchild)
            .await
            .is_err()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_turn_s_limit_never_hides_a_reported_reset(db: PgPool) {
    use crate::quota::{self, Observation};
    let failed_at = Utc::now();
    // Claude Code reported the limit, with a reset hours away, just before the turn failed on it.
    let report = Observation {
        banked: None,
        observed_at: failed_at - Duration::seconds(1),
        limited: true,
        resets_at: Some(failed_at + Duration::hours(5)),
        windows: Default::default(),
    };
    let reset = |quota: Option<sloppod_protocol::api::Quota>| {
        let quota = quota.unwrap();
        assert!(quota.limited);
        quota
            .resets_at
            .unwrap()
            .parse::<chrono::DateTime<Utc>>()
            .unwrap()
    };
    // Stored before the failure is kept: the guess doesn't replace it.
    let first = credential(&db, "dev", "claude").await;
    quota::store(&db, first, &report).await.unwrap();
    assert!(
        !quota::mark_limited(&db, first, None, failed_at)
            .await
            .unwrap()
    );
    let kept = reset(quota::for_credential(&db, first, failed_at).await.unwrap());
    assert!(kept > failed_at + Duration::hours(4), "{kept}");
    // Stored after it, it replaces the guess.
    let second = credential(&db, "other", "claude").await;
    assert!(
        quota::mark_limited(&db, second, None, failed_at)
            .await
            .unwrap()
    );
    let guessed = reset(quota::for_credential(&db, second, failed_at).await.unwrap());
    assert!(guessed < failed_at + Duration::hours(1), "{guessed}");
    quota::store(&db, second, &report).await.unwrap();
    let kept = reset(quota::for_credential(&db, second, failed_at).await.unwrap());
    assert!(kept > failed_at + Duration::hours(4), "{kept}");
}
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_quota_keeps_the_windows_a_report_leaves_out(db: PgPool) {
    use crate::quota::{self, Observation, Window};
    use sloppod_protocol::api::QuotaStatus;
    let claude = credential(&db, "dev", "claude").await;
    credential(&db, "someone", "claude").await;
    let window = |utilization: f64, status| Window {
        utilization: Some(utilization),
        resets_at: Some(Utc::now() + Duration::hours(3)),
        status,
        refused: None,
    };
    let first = Utc::now() - Duration::minutes(10);
    let both = Observation {
        banked: None,
        observed_at: first,
        limited: false,
        resets_at: None,
        windows: [
            ("five_hour".to_owned(), window(0.5, QuotaStatus::Allowed)),
            ("seven_day".to_owned(), window(0.8, QuotaStatus::Warning)),
        ]
        .into(),
    };
    assert_eq!(quota::store(&db, claude, &both).await.unwrap(), None);
    let reset_at = Utc::now() + Duration::hours(1);
    let refused = Observation {
        banked: None,
        observed_at: first + Duration::minutes(5),
        limited: true,
        resets_at: Some(reset_at),
        windows: [("five_hour".to_owned(), window(1.0, QuotaStatus::Rejected))].into(),
    };
    // It says when a report starts the limit, and when one ends it, not when one changes nothing.
    assert_eq!(
        quota::store(&db, claude, &refused).await.unwrap(),
        Some(true)
    );
    // A report from between the two that arrives late changes nothing they both had.
    let late = Observation {
        banked: None,
        observed_at: first + Duration::minutes(1),
        limited: false,
        resets_at: None,
        windows: [("five_hour".to_owned(), window(0.6, QuotaStatus::Allowed))].into(),
    };
    assert_eq!(quota::store(&db, claude, &late).await.unwrap(), None);

    let quotas = quota::list(&db, "dev", Utc::now()).await.unwrap();
    assert_eq!(quotas.len(), 1);
    let quota = &quotas[0];
    assert_eq!(
        (quota.credential_id, quota.kind.as_str()),
        (claude, "claude")
    );
    assert!(quota.limited);
    let windows: Vec<_> = quota
        .windows
        .iter()
        .map(|w| (w.window.as_str(), w.utilization, w.status))
        .collect();
    assert_eq!(
        windows,
        [
            ("five_hour", Some(1.0), QuotaStatus::Rejected),
            ("seven_day", Some(0.8), QuotaStatus::Warning)
        ]
    );
    // Once the reset has passed, it's over.
    let later = quota::for_credential(&db, claude, reset_at + Duration::minutes(1))
        .await
        .unwrap()
        .unwrap();
    assert!(!later.limited);
    // A newer report that says it isn't limited ends it.
    let lifted = Observation {
        banked: None,
        observed_at: first + Duration::minutes(6),
        limited: false,
        resets_at: None,
        windows: Default::default(),
    };
    assert_eq!(
        quota::store(&db, claude, &lifted).await.unwrap(),
        Some(false)
    );
    // Only the owner's own credentials, and only those with a report.
    assert!(
        quota::list(&db, "someone", Utc::now())
            .await
            .unwrap()
            .is_empty()
    );

    sqlx::query("delete from credentials where id = $1")
        .bind(claude)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        quota::list(&db, "dev", Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_review_round_counts_its_wait_for_the_usage_limit_across_a_restart(db: PgPool) {
    use crate::reviews::{paused, round_timed_out};

    let author = session(&db, "dev").await;
    let p = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"n": 1}),
    )
    .await
    .unwrap()
    .id;
    let round = db::start_review_round(&db, p, "aaa", None).await.unwrap();
    let started = db::reviews(&db, p).await.unwrap()[0].created_at;

    // The reviewer worked 10 minutes, then hit its usage limit; the runtime was down for the hour that followed,
    // and the limit reset meanwhile.
    let limited_at = started + Duration::minutes(10);
    db::pause_review(&db, p, round, limited_at).await.unwrap();
    db::pause_review(&db, p, round, limited_at + Duration::minutes(1))
        .await
        .unwrap();
    let back = limited_at + Duration::minutes(61);
    let row = &db::reviews(&db, p).await.unwrap()[0];
    assert_eq!(paused(row, back), Duration::minutes(61));

    // The first check after the restart ends the wait then, downtime included.
    db::unpause_review(&db, p, round, back).await.unwrap();
    let row = &db::reviews(&db, p).await.unwrap()[0];
    assert_eq!(row.paused_seconds, 61 * 60);
    assert_eq!(row.paused_since, None);
    // It keeps the 20 minutes of its 30 it hadn't used.
    let at = |minutes| back + Duration::minutes(minutes);
    assert!(!round_timed_out(
        row.created_at,
        paused(row, at(20)),
        false,
        at(20)
    ));
    assert!(round_timed_out(
        row.created_at,
        paused(row, at(21)),
        false,
        at(21)
    ));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_review_round_keeps_a_wait_the_runtime_went_down_in_before_its_watcher_saw_it(
    db: PgPool,
) {
    use crate::reviews::{paused, round_timed_out};

    let author = session(&db, "dev").await;
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    let p = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"n": 1}),
    )
    .await
    .unwrap()
    .id;
    db::set_review_session(&db, p, reviewer).await.unwrap();
    let round = db::start_review_round(&db, p, "aaa", None).await.unwrap();
    let started = db::reviews(&db, p).await.unwrap()[0].created_at;

    // The reviewer hits its limit after 10 minutes, and the runtime stops before the round's watcher looks again.
    let hit = started + Duration::minutes(10);
    db::pause_reviewer(&db, reviewer, hit).await.unwrap();
    // An hour later it's back, the limit reset meanwhile: the watcher's first check ends the wait.
    let back = hit + Duration::minutes(60);
    db::unpause_review(&db, p, round, back).await.unwrap();
    let row = &db::reviews(&db, p).await.unwrap()[0];
    assert_eq!(row.paused_seconds, 60 * 60);
    // The reviewer keeps the 20 minutes of its 30 it hadn't used.
    let at = |minutes| back + Duration::minutes(minutes);
    assert!(!round_timed_out(
        row.created_at,
        paused(row, at(20)),
        false,
        at(20)
    ));
    assert!(round_timed_out(
        row.created_at,
        paused(row, at(21)),
        false,
        at(21)
    ));

    // Ended in the same write as the reviewer session's wait, not at the watcher's next look: a restart later
    // counts no downtime.
    db::pause_reviewer(&db, reviewer, at(30)).await.unwrap();
    db::set_limited_until(&db, reviewer, Some(at(40)))
        .await
        .unwrap();
    let ended = db::end_limit(&db, reviewer, at(40)).await.unwrap().unwrap();
    assert_eq!(ended.limited_until, None);
    db::unpause_review(&db, p, round, at(100)).await.unwrap();
    let row = &db::reviews(&db, p).await.unwrap()[0];
    assert_eq!(row.paused_seconds, 70 * 60);
    assert_eq!(row.paused_since, None);

    // A round that has its verdict isn't paused.
    db::finish_review_round(&db, p, "approve", "Fine.", &json!([]), &json!([]))
        .await
        .unwrap();
    db::pause_reviewer(&db, reviewer, back).await.unwrap();
    assert_eq!(db::reviews(&db, p).await.unwrap()[0].paused_since, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_grant_can_run_out_be_narrowed_and_be_revoked(db: PgPool) {
    use sloppod_contracts::Grant;

    let s = session(&db, "dev").await;
    let capabilities = |row: &db::SessionRow| {
        row.grants()
            .iter()
            .map(|g| g.capability.clone())
            .collect::<Vec<_>>()
    };
    let soon = db::grant(
        &db,
        s,
        &Grant::new("packages", json!({})),
        Some(Utc::now() + Duration::hours(1)),
    )
    .await
    .unwrap();
    let repo = db::grant(
        &db,
        s,
        &Grant::new(
            "repo",
            json!({"repo": "a/b", "access": "rw", "branch": "sloppod/1"}),
        ),
        None,
    )
    .await
    .unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(capabilities(&row), ["packages", "repo"]);
    let api = row.to_api();
    assert_eq!(api.grants[0].id, Some(soon));
    assert!(api.grants[0].expires_at.is_some());
    assert!(api.grants[1].expires_at.is_none());

    // Narrowed: the repository becomes read only.
    let narrower =
        crate::grants::narrowed(&db::session_grant(&db, s, repo).await.unwrap().unwrap()).unwrap();
    assert!(
        db::change_grant(&db, s, repo, Some(&narrower), None)
            .await
            .unwrap()
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.grants()[1].param("access"), Some("ro"));

    // Run out: gone from the session at once, before the sweeper removes it.
    assert!(
        db::change_grant(
            &db,
            s,
            soon,
            None,
            Some(Some(Utc::now() - Duration::seconds(1)))
        )
        .await
        .unwrap()
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(capabilities(&row), ["repo"]);
    assert!(db::session_grant(&db, s, soon).await.unwrap().is_none());
    let swept = db::sweep_expired_grants(&db).await.unwrap();
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].0, s);
    assert_eq!(swept[0].1.capability, "packages");

    // Revoked: returned once, then gone; another owner's session can't be named.
    let revoked = db::revoke_grant(&db, s, repo).await.unwrap().unwrap();
    assert_eq!(revoked.capability, "repo");
    assert!(db::revoke_grant(&db, s, repo).await.unwrap().is_none());
    let other = session(&db, "someone").await;
    let theirs = db::grant(&db, other, &Grant::new("docs", json!({})), None)
        .await
        .unwrap();
    assert!(db::revoke_grant(&db, s, theirs).await.unwrap().is_none());
}

/// A `github-user` credential of `owner`'s, stored as adding one would, without asking GitHub.
async fn github_token(
    db: &PgPool,
    credentials: &crate::credentials::Credentials,
    vault: &crate::vault::Vault,
    owner: &str,
    login: &str,
    repositories: &[&str],
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into credentials (id, owner, kind, name, config, secret, is_default) \
         values ($1, $2, 'github-user', $3, $4, $5, false)",
    )
    .bind(id)
    .bind(owner)
    .bind(login)
    .bind(json!({"login": login, "repositories": repositories, "more_repositories": false}))
    .bind(vault.encrypt(b"github_pat_x").unwrap())
    .execute(db)
    .await
    .unwrap();
    assert!(
        credentials
            .github_user(owner, &id.to_string())
            .await
            .unwrap()
            .is_some()
    );
    id
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_agent_asks_to_act_as_the_owner_and_the_owner_picks_the_token(db: PgPool) {
    use base64::Engine;
    use sloppod_contracts::ProposalKind;
    use std::sync::Arc;

    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let vault = crate::vault::Vault::from_base64(&key).unwrap();
    let credentials = Arc::new(
        crate::credentials::Credentials::new(
            db.clone(),
            crate::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap(),
    );
    let kind = crate::proposals::ActAsOwner::new(db.clone(), credentials.clone());
    let id = session(&db, "dev").await;
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = |repo: &str| json!({"repo": repo, "reason": "the App isn't installed there"});

    let none = kind
        .prepare(&context().await, ask("dev/private"))
        .await
        .unwrap_err();
    assert!(none.0.contains("no GitHub token"), "{}", none.0);

    let work = github_token(&db, &credentials, &vault, "dev", "dev-work", &["org/tools"]).await;
    let mine = github_token(&db, &credentials, &vault, "dev", "dev", &["Dev/Private"]).await;
    github_token(
        &db,
        &credentials,
        &vault,
        "other",
        "other",
        &["dev/private"],
    )
    .await;
    let unreached = kind
        .prepare(&context().await, ask("dev/elsewhere"))
        .await
        .unwrap_err();
    assert!(
        unreached
            .0
            .contains("none of the user's GitHub tokens reach"),
        "{}",
        unreached.0
    );

    // The token that reaches it, under GitHub's name for it.
    let payload = kind
        .prepare(&context().await, ask("dev/private"))
        .await
        .unwrap();
    assert_eq!(payload["repo"], "Dev/Private");
    assert_eq!(payload["credential"], mine.to_string());
    assert_eq!(payload["login"], "dev");

    // The owner picks a token that doesn't reach it: nothing is granted.
    let other = kind
        .edit(&payload, &json!({"credential": work.to_string()}))
        .unwrap();
    assert!(other.get("login").is_none());
    assert!(
        kind.execute(&context().await, Uuid::now_v7(), &other)
            .await
            .is_err()
    );
    assert!(context().await.writable_repo_for("dev/private").is_none());

    // Picking which identity is always a person's call (ADR 28).
    assert!(!kind.standing_approvable());
    let done = kind
        .execute(&context().await, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert_eq!(done["login"], "dev");
    let granted = context().await;
    assert_eq!(
        granted.repo_credential("dev/private"),
        Some(mine.to_string().as_str())
    );
    assert_eq!(granted.repo_acting_as("dev/private"), Some("dev"));
    assert!(granted.writable_repo_for("dev/private").is_some());
    let again = kind
        .prepare(&granted, ask("dev/private"))
        .await
        .unwrap_err();
    assert!(again.0.contains("already acts as dev"), "{}", again.0);
}

/// A `forgejo` credential of dev's on git.example.com, stored as adding one would, without asking it.
async fn forgejo_token(db: &PgPool, login: &str, account: &str, reaches: &str, push: bool) -> Uuid {
    let id = Uuid::now_v7();
    let writable: &[&str] = if push { &[reaches] } else { &[] };
    sqlx::query(
        "insert into credentials (id, owner, kind, name, config, secret, is_default) \
         values ($1, 'dev', 'forgejo', $2, $3, '', false)",
    )
    .bind(id)
    .bind(id.to_string())
    .bind(json!({
        "host": "git.example.com", "login": login, "account": account, "repositories": [reaches],
        "writable": writable, "more_repositories": false, "listed": true,
    }))
    .execute(db)
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_forgejo_s_repository_is_asked_for_as_a_bot_and_only_by_name_as_the_owner(db: PgPool) {
    use base64::Engine;
    use sloppod_contracts::ProposalKind;
    use std::sync::Arc;

    const REPO: &str = "git.example.com/o/r";
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let vault = crate::vault::Vault::from_base64(&key).unwrap();
    let credentials = Arc::new(
        crate::credentials::Credentials::new(db.clone(), vault)
            .await
            .unwrap(),
    );
    let access = crate::proposals::RepoAccess::new(db.clone(), credentials.clone());
    let act_as = crate::proposals::ActAsOwner::new(db.clone(), credentials.clone());
    let id = session(&db, "dev").await;
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = json!({"repo": REPO, "reason": "to fix it"});

    // The owner's own token, and a bot's that only reads, aren't what `request_repository` grants.
    let mine = forgejo_token(&db, "ada", "personal", REPO, true).await;
    forgejo_token(&db, "reader", "bot", REPO, false).await;
    let refused = access
        .prepare(&context().await, ask.clone())
        .await
        .unwrap_err();
    assert!(refused.0.contains("no bot of the user's"), "{}", refused.0);
    assert!(refused.0.contains("request_owner_identity"));

    let bot = forgejo_token(&db, "helper", "bot", REPO, true).await;
    let payload = access.prepare(&context().await, ask.clone()).await.unwrap();
    assert_eq!(payload["credential"], bot.to_string());
    assert!(access.summary(&payload).contains("as the bot helper"));
    // A payload naming the owner's token isn't carried out.
    let mut swapped = payload.clone();
    swapped["credential"] = json!(mine.to_string());
    assert!(
        access
            .execute(&context().await, Uuid::now_v7(), &swapped)
            .await
            .is_err()
    );
    assert!(context().await.writable_repo_for(REPO).is_none());
    let done = access
        .execute(&context().await, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    let said = done["message"].as_str().unwrap();
    assert!(
        said.contains(
            "`git clone https://git.example.com/o/r /workspace/repos/git.example.com/o/r`"
        ),
        "{said}"
    );
    assert!(
        said.contains("helper, a bot's account") && !said.contains("their own"),
        "{said}"
    );
    let granted = context().await;
    assert_eq!(
        granted.repo_credential(REPO),
        Some(bot.to_string().as_str())
    );
    assert!(!granted.repo_as_person(REPO));
    // Nothing on it goes to GitHub.
    let refused = crate::proposals::github_for(&credentials, &granted, REPO).await;
    assert!(
        refused
            .err()
            .is_some_and(|e| e.0.contains("on a Forgejo yet"))
    );

    // Holding it as the bot, the session can still ask to act as the owner there, with a token of theirs alone.
    let payload = act_as.prepare(&granted, ask.clone()).await.unwrap();
    assert_eq!(payload["credential"], mine.to_string());
    let detail = act_as.detail(&granted, &payload).await.unwrap();
    assert_eq!(detail["tokens"].as_array().unwrap().len(), 1);
    let bots = act_as
        .edit(&payload, &json!({"credential": bot.to_string()}))
        .unwrap();
    assert!(
        act_as
            .execute(&granted, Uuid::now_v7(), &bots)
            .await
            .is_err()
    );
    let done = act_as
        .execute(&granted, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert!(
        done["message"]
            .as_str()
            .unwrap()
            .contains("their own Forgejo token")
    );
    let granted = context().await;
    assert!(granted.repo_as_person(REPO));
    assert_eq!(granted.repo_acting_as(REPO), Some("ada"));
    assert!(act_as.prepare(&granted, ask.clone()).await.is_err());

    // A sub-session asks for neither.
    let child = session(&db, "dev").await;
    db::set_parent(&db, child, id).await.unwrap();
    let child = db::get_session(&db, child).await.unwrap().unwrap();
    assert!(access.prepare(&child.context(), ask.clone()).await.is_err());
    assert!(act_as.prepare(&child.context(), ask).await.is_err());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_forgejo_grant_whose_token_cant_reach_it_is_pointed_out(db: PgPool) {
    use sloppod_contracts::Grant;

    let credentials = grant_credentials(&db).await;
    let bot = forgejo_token(&db, "helper", "bot", "git.example.com/o/r", true).await;
    let warned = async |repo: &str, credential: Option<Uuid>| {
        let mut params = json!({"repo": repo, "access": "rw"});
        if let Some(credential) = credential {
            params["credential"] = json!(credential.to_string());
        }
        crate::grants::reach_warning(&credentials, "dev", &Grant::new("repo", params)).await
    };
    assert_eq!(warned("git.example.com/o/r", Some(bot)).await, None);
    for (repo, credential, why) in [
        ("git.example.com/o/other", Some(bot), "doesn't reach it"),
        ("git.other.com/o/r", Some(bot), "doesn't reach it"),
        (
            "git.example.com/o/r",
            Some(Uuid::nil()),
            "Forgejo token it acts with on git.example.com/o/r is gone",
        ),
        ("git.example.com/o/r", None, "names no token"),
    ] {
        let said = warned(repo, credential).await.unwrap();
        assert!(said.contains(why) && !said.contains("GitHub"), "{said}");
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_branch_on_a_forgejo_is_asked_for_by_name_or_by_pull_request(db: PgPool) {
    use sloppod_contracts::{Grant, ProposalKind};
    use sloppod_forgejo::tests::{Fake, HOST, serve};

    let credentials = grant_credentials(&db).await;
    let fake = Fake::with_repo("o/r");
    fake.commit("o/r", "feat/x", "Change", &[("a", Some("a"))]);
    let number = fake.open_pull("o/r", "feat/x", "main");
    let theirs = fake.open_pull("o/r", "feat/x", "main");
    fake.pull("o/r", theirs, |p| p.head_repo = Some("ada/r".into()));
    let closed = fake.open_pull("o/r", "feat/x", "main");
    fake.pull("o/r", closed, |p| p.open = false);
    let (_fake, forgejo) = serve(fake).await;
    let token = credentials
        .add_forgejo_client("dev", json!({"account": "bot"}), forgejo)
        .await;
    let repo = format!("{HOST}/o/r");
    let id = session(&db, "dev").await;
    db::add_grant(
        &db,
        id,
        &Grant::new(
            "repo",
            json!({
                "repo": repo, "access": "rw", "branches": "named", "credential": token.to_string(), "account": "bot",
            }),
        ),
    )
    .await
    .unwrap();
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    let kind = crate::proposals::GrantRequest::new(db.clone(), credentials.clone(), Vec::new());
    let ask = async |params: Value| {
        let mut params = params;
        params["repo"] = json!(repo);
        let asked = json!({"capability": "branch", "params": params, "reason": "r"});
        kind.prepare(&context, asked).await
    };

    let pull = ask(json!({"pull": number})).await.unwrap();
    assert_eq!(pull["params"]["branch"], "feat/x");
    assert_eq!(pull["params"]["title"], "Change feat/x");
    assert_eq!(
        pull["params"]["url"],
        format!("https://{HOST}/o/r/pulls/{number}")
    );
    let fork = ask(json!({"pull": theirs})).await.unwrap_err();
    assert!(
        fork.0.contains(&format!("is on {HOST}/ada/r")),
        "{}",
        fork.0
    );
    let shut = ask(json!({"pull": closed})).await.unwrap_err();
    assert!(shut.0.contains("isn't open"), "{}", shut.0);

    let there = ask(json!({"branch": "feat/x"})).await.unwrap();
    assert_eq!(there["params"]["exists"], true);
    let new = ask(json!({"branch": "feat/y"})).await.unwrap();
    assert_eq!(new["params"]["exists"], false);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proposal_carries_over_the_review_its_sub_session_s_report_passed(db: PgPool) {
    use sloppod_contracts::ReviewSubject;

    let parent = session(&db, "dev").await;
    let child = session(&db, "dev").await;
    let stranger = session(&db, "dev").await;
    db::set_parent(&db, child, parent).await.unwrap();
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    let report = db::insert_proposal(
        &db,
        child,
        "sloppod.session.report",
        ProposalStatus::Executed,
        &json!({"repo": "o/r", "head": "sloppod/p-child", "head_sha": "c0ffee", "review": {"verdict": "pass"}}),
    )
    .await
    .unwrap();
    db::set_review_session(&db, report.id, reviewer)
        .await
        .unwrap();

    let subject = ReviewSubject {
        repo: "O/R".into(),
        base: "main".into(),
        head: "sloppod/p".into(),
        head_sha: "beef".into(),
        title: "Fix".into(),
        body: String::new(),
        describes_change: true,
        whole: false,
    };
    let parent_row = db::get_session(&db, parent).await.unwrap().unwrap();
    let reports = |kind: &str| kind == "sloppod.session.report";
    let carried =
        crate::reviews::carried_over_in(&db, &parent_row, &child.to_string(), &subject, reports)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        (carried.reviewer, carried.sha.as_str()),
        (reviewer, "c0ffee")
    );
    assert_eq!(carried.head, "sloppod/p-child");

    // Only a sub-session of the proposer's, and only a review that passed, of the same repository.
    assert!(
        crate::reviews::carried_over_in(&db, &parent_row, &stranger.to_string(), &subject, reports)
            .await
            .is_err()
    );
    let elsewhere = ReviewSubject {
        repo: "o/other".into(),
        ..subject.clone()
    };
    assert!(
        crate::reviews::carried_over_in(&db, &parent_row, &child.to_string(), &elsewhere, reports)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::reviews::carried_over_in(&db, &parent_row, &child.to_string(), &subject, |_| false)
            .await
            .unwrap()
            .is_none(),
        "a kind that doesn't carry its review over"
    );

    // Kept for a day after the report was decided, unless a proposal is in review with it.
    sqlx::query("update proposals set decided_at = now() - interval '2 days' where id = $1")
        .bind(report.id)
        .execute(&db)
        .await
        .unwrap();
    let day_ago = Utc::now() - Duration::hours(24);
    assert!(
        db::idle_review_sessions(&db, day_ago)
            .await
            .unwrap()
            .contains(&reviewer)
    );
    assert!(
        !db::has_active_review(&db, reviewer).await.unwrap(),
        "the report is done"
    );
    let pr = db::insert_proposal(
        &db,
        parent,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap();
    assert!(db::claim_reviewer(&db, pr.id, reviewer).await.unwrap());
    assert!(db::has_active_review(&db, reviewer).await.unwrap());
    assert!(
        !db::idle_review_sessions(&db, day_ago)
            .await
            .unwrap()
            .contains(&reviewer)
    );
    // Its verdict is the PR's, not the executed report's, though both name the reviewer.
    assert_eq!(
        db::reviewed_proposal(&db, reviewer)
            .await
            .unwrap()
            .unwrap()
            .id,
        pr.id
    );
    // A second proposal carrying the same review over doesn't get the busy reviewer, and starts afresh.
    let again = db::insert_proposal(
        &db,
        parent,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap();
    assert!(!db::claim_reviewer(&db, again.id, reviewer).await.unwrap());
    assert!(
        crate::reviews::carried_over_in(&db, &parent_row, &child.to_string(), &subject, reports)
            .await
            .unwrap()
            .is_none(),
        "a reviewer that's reviewing something isn't offered"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_review_carried_over_again_after_its_proposal_ended_is_claimed_or_refused(db: PgPool) {
    use sloppod_contracts::ReviewSubject;

    let parent = session(&db, "dev").await;
    let child = session(&db, "dev").await;
    db::set_parent(&db, child, parent).await.unwrap();
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    let report = db::insert_proposal(
        &db,
        child,
        "sloppod.session.report",
        ProposalStatus::Executed,
        &json!({"repo": "o/r", "head": "sloppod/p-child", "head_sha": "c0ffee", "review": {"verdict": "pass"}}),
    )
    .await
    .unwrap();
    db::set_review_session(&db, report.id, reviewer)
        .await
        .unwrap();
    let subject = ReviewSubject {
        repo: "o/r".into(),
        base: "main".into(),
        head: "sloppod/p".into(),
        head_sha: "beef".into(),
        title: "Fix".into(),
        body: String::new(),
        describes_change: true,
        whole: false,
    };
    let parent_row = db::get_session(&db, parent).await.unwrap().unwrap();
    let reports = |kind: &str| kind == "sloppod.session.report";
    let offered = || async {
        crate::reviews::carried_over_in(&db, &parent_row, &child.to_string(), &subject, reports)
            .await
            .unwrap()
            .map(|c| c.reviewer)
    };
    let propose = || async {
        db::insert_proposal(
            &db,
            parent,
            "github.pr.create",
            ProposalStatus::InReview,
            &json!({}),
        )
        .await
        .unwrap()
    };

    // Carried over, passed, then withdrawn by the parent; then carried over, passed, and rejected by the user.
    let withdrawn = propose().await;
    assert_eq!(offered().await, Some(reviewer));
    assert!(
        db::claim_reviewer(&db, withdrawn.id, reviewer)
            .await
            .unwrap()
    );
    db::move_proposal(
        &db,
        withdrawn.id,
        ProposalStatus::InReview,
        ProposalStatus::Pending,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    db::withdraw_proposal(&db, withdrawn.id, parent, None)
        .await
        .unwrap()
        .unwrap();
    // Ending a proposal whose review was carried over keeps its reviewer (`reviews::finish`) rather than deleting it.
    assert!(db::reviewer_carried_over(&db, reviewer).await.unwrap());

    let rejected = propose().await;
    assert_eq!(offered().await, Some(reviewer));
    assert!(
        db::claim_reviewer(&db, rejected.id, reviewer)
            .await
            .unwrap()
    );
    // Nothing retires a reviewer a proposal is reviewing with.
    assert!(!db::retire_reviewer(&db, reviewer).await.unwrap());
    db::move_proposal(
        &db,
        rejected.id,
        ProposalStatus::InReview,
        ProposalStatus::Pending,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    db::decide_proposal(
        &db,
        rejected.id,
        ProposalStatus::Rejected,
        &json!({}),
        None,
        "dev",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(db::reviewer_carried_over(&db, reviewer).await.unwrap());

    let third = propose().await;
    assert_eq!(offered().await, Some(reviewer));
    assert!(db::claim_reviewer(&db, third.id, reviewer).await.unwrap());
    db::withdraw_proposal(&db, third.id, parent, None)
        .await
        .unwrap()
        .unwrap();

    // Once it's retired, it's neither offered nor claimed, so the next proposal's review starts afresh.
    assert!(db::retire_reviewer(&db, reviewer).await.unwrap());
    let fourth = propose().await;
    assert_eq!(offered().await, None);
    assert!(!db::claim_reviewer(&db, fourth.id, reviewer).await.unwrap());

    // A reviewer that was stopped without being marked deleted (before #359) isn't claimed either.
    let stopped = session_of_kind(&db, "dev", SessionKind::Review).await;
    db::set_phase(&db, stopped, Phase::Stopped).await.unwrap();
    assert!(!db::claim_reviewer(&db, fourth.id, stopped).await.unwrap());

    // One that never reviewed more than one proposal isn't carried over, and is deleted when its proposal ends.
    assert!(!db::reviewer_carried_over(&db, stopped).await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_owner_defines_a_capability_grants_it_and_deletes_it(db: PgPool) {
    use crate::definitions::{self, NewDefinition};

    let new = NewDefinition {
        name: "victorialogs".into(),
        description: "Production logs, through VictoriaLogs' MCP server".into(),
        mcp_url: "http://vl-mcp.monitoring.svc:8080/mcp".into(),
        credential_id: None,
    };
    let defined = definitions::create(&db, "dev", &new)
        .await
        .unwrap()
        .unwrap();
    assert!(
        definitions::create(&db, "dev", &new)
            .await
            .unwrap()
            .is_none(),
        "one per name"
    );
    assert!(
        definitions::create(&db, "other", &new)
            .await
            .unwrap()
            .is_some(),
        "per owner"
    );
    assert_eq!(
        definitions::named(&db, "dev", "victorialogs")
            .await
            .unwrap()
            .unwrap()
            .id,
        defined.id
    );
    assert!(
        definitions::named(&db, "nobody", "victorialogs")
            .await
            .unwrap()
            .is_none()
    );

    // Granted, it's the session's under its name, and says what it is.
    let id = session(&db, "dev").await;
    db::grant(&db, id, &definitions::grant(&defined), None)
        .await
        .unwrap();
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert!(context.has("victorialogs"));
    assert_eq!(
        definitions::servers(&context.grants, "http://127.0.0.1:7777"),
        [(
            "victorialogs".to_owned(),
            "http://127.0.0.1:7777/servers/victorialogs".to_owned()
        )]
    );

    assert!(
        !definitions::delete(&db, "other", defined.id).await.unwrap(),
        "only its owner's"
    );
    assert!(definitions::delete(&db, "dev", defined.id).await.unwrap());
    assert!(
        definitions::named(&db, "dev", "victorialogs")
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_a_session_s_grants_reach_its_servers(db: PgPool) {
    use crate::definitions::{self, NewDefinition, Upstream};
    use axum::http::StatusCode;
    use sloppod_contracts::{Grant, capability};

    let new = NewDefinition {
        name: "victorialogs".into(),
        description: "Production logs".into(),
        mcp_url: "http://vl-mcp.monitoring.svc:8080/mcp".into(),
        credential_id: None,
    };
    let defined = definitions::create(&db, "dev", &new)
        .await
        .unwrap()
        .unwrap();
    let granted = session(&db, "dev").await;
    for grant in [
        Grant::new(capability::DOCS, json!({})),
        Grant::new(capability::GITHUB, json!({})),
        definitions::grant(&defined),
    ] {
        db::grant(&db, granted, &grant, None).await.unwrap();
    }
    let grants = db::get_session(&db, granted)
        .await
        .unwrap()
        .unwrap()
        .context()
        .grants;
    let upstream = |grants: Vec<Grant>, name: &'static str| {
        let db = db.clone();
        async move {
            definitions::upstream(&db, &Default::default(), "dev", &grants, name)
                .await
                .unwrap()
                .map_err(|(status, _)| status)
        }
    };

    // A docs grant puts docs in the agent's servers, served by the runtime like a definition's.
    assert_eq!(
        definitions::servers(&grants, "http://127.0.0.1:7777"),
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
    assert_eq!(
        upstream(grants.clone(), "docs").await,
        Ok(Upstream {
            mcp_url: "https://mcp.context7.com/mcp".into(),
            credential_id: None
        })
    );
    assert_eq!(
        upstream(grants.clone(), "victorialogs").await,
        Ok(Upstream {
            mcp_url: new.mcp_url.clone(),
            credential_id: None
        })
    );
    // A grant that isn't of a server, and names it doesn't hold, reach nothing.
    for name in ["github", "model", "sloppod", "metrics"] {
        assert_eq!(
            upstream(grants.clone(), name).await,
            Err(StatusCode::FORBIDDEN),
            "{name}"
        );
    }
    // Nor does a session without the grants.
    for name in ["docs", "victorialogs"] {
        assert_eq!(
            upstream(Vec::new(), name).await,
            Err(StatusCode::FORBIDDEN),
            "{name}"
        );
    }

    // Deleted, the definition is gone; made again under its name, it isn't the one granted.
    assert!(definitions::delete(&db, "dev", defined.id).await.unwrap());
    assert_eq!(
        upstream(grants.clone(), "victorialogs").await,
        Err(StatusCode::NOT_FOUND)
    );
    definitions::create(&db, "dev", &new)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        upstream(grants.clone(), "victorialogs").await,
        Err(StatusCode::FORBIDDEN)
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_owner_adds_an_offered_server_which_follows_its_source(db: PgPool) {
    use crate::definitions::{self, Added, Updated};
    use crate::sources::{Fake, Sources};
    use sloppod_protocol::api::{AddOfferedServer, DefinitionUpdate};

    let fake = Arc::new(Fake::default());
    fake.set("fetch", Some("http://fetch.tools.svc:8080/mcp"), true, &[]);
    fake.set(
        "search",
        Some("https://search.example/mcp"),
        true,
        &["X-API-Key"],
    );
    let mut sources = Sources::default();
    sources.register(fake.clone());

    // Every source's servers are offered, and found by reference.
    let mut offered: Vec<_> = sources
        .offered()
        .await
        .into_iter()
        .map(|s| s.name)
        .collect();
    offered.sort();
    assert_eq!(offered, ["fetch", "search"]);
    assert!(sources.find("fake/fetch").await.is_some());
    assert!(sources.find("fake/nothing").await.is_none());

    let add = |reference: &str, name: &str| AddOfferedServer {
        reference: reference.into(),
        name: name.into(),
        description: "Fetches web pages".into(),
        credential_id: None,
    };
    let added = |result: Added| match result {
        Added::Done(definition) => definition,
        other => panic!("{other:?}"),
    };
    let fetch = added(
        definitions::add_offered(&db, &sources, "dev", &add("fake/fetch", "fetch"), None)
            .await
            .unwrap(),
    );
    assert_eq!(fetch.mcp_url, "http://fetch.tools.svc:8080/mcp");
    let source = &fetch.source.as_ref().expect("it records its source").0;
    assert_eq!(
        (
            source.reference.as_str(),
            source.kind.as_str(),
            source.object.as_str()
        ),
        ("fake/fetch", "MCPServer", "tools/fetch")
    );
    assert!(matches!(
        definitions::add_offered(&db, &sources, "dev", &add("fake/fetch", "fetch"), None)
            .await
            .unwrap(),
        Added::Taken
    ));
    assert!(matches!(
        definitions::add_offered(&db, &sources, "dev", &add("fake/gone", "gone"), None)
            .await
            .unwrap(),
        Added::NotOffered
    ));
    assert!(matches!(
        definitions::add_offered(&db, &sources, "dev", &add("fake/fetch", "Fetch!"), None)
            .await
            .unwrap(),
        Added::Invalid(_)
    ));

    // A server that takes a header from a Secret needs a token credential naming it.
    for credential in [None, Some(None), Some(Some("x-other"))] {
        assert!(
            matches!(
                definitions::add_offered(
                    &db,
                    &sources,
                    "dev",
                    &add("fake/search", "search"),
                    credential
                )
                .await
                .unwrap(),
                Added::Invalid(_)
            ),
            "{credential:?}"
        );
    }
    added(
        definitions::add_offered(
            &db,
            &sources,
            "dev",
            &add("fake/search", "search"),
            Some(Some("x-api-key")),
        )
        .await
        .unwrap(),
    );

    // Listed, it shows where its object is now and whether it's available; a typed one shows neither.
    let typed = definitions::create(
        &db,
        "dev",
        &definitions::NewDefinition {
            name: "logs".into(),
            description: "Production logs".into(),
            mcp_url: "http://vl:8080/mcp".into(),
            credential_id: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    fake.set(
        "fetch",
        Some("http://fetch-2.tools.svc:8080/mcp"),
        true,
        &[],
    );
    let listed = definitions::shown(&sources, definitions::list(&db, "dev").await.unwrap()).await;
    let by_name = |name: &str| listed.iter().find(|d| d.name == name).unwrap().clone();
    assert_eq!(
        by_name("fetch").mcp_url,
        "http://fetch-2.tools.svc:8080/mcp"
    );
    assert_eq!(by_name("fetch").available, Some(true));
    assert_eq!(by_name("logs").available, None);
    // Unavailable as the proxy judges it: with a URL it won't serve, or gone.
    fake.set("fetch", Some("ftp://fetch"), true, &[]);
    let listed = definitions::shown(&sources, definitions::list(&db, "dev").await.unwrap()).await;
    let fetch_now = listed.iter().find(|d| d.name == "fetch").unwrap();
    assert_eq!(fetch_now.available, Some(false));
    fake.remove("fetch");
    let listed = definitions::shown(&sources, definitions::list(&db, "dev").await.unwrap()).await;
    let fetch_now = listed.iter().find(|d| d.name == "fetch").unwrap();
    assert_eq!(fetch_now.available, Some(false));

    // Its URL isn't the owner's to edit; its description and credential are, as is a typed one's URL.
    let url = DefinitionUpdate {
        mcp_url: Some("http://elsewhere:8080/mcp".into()),
        ..Default::default()
    };
    assert!(matches!(
        definitions::update(&db, "dev", fetch.id, &url)
            .await
            .unwrap(),
        Updated::Sourced
    ));
    let described = DefinitionUpdate {
        description: Some("Fetches pages".into()),
        ..Default::default()
    };
    match definitions::update(&db, "dev", fetch.id, &described)
        .await
        .unwrap()
    {
        Updated::Done(definition) => {
            assert_eq!(definition.description, "Fetches pages");
            assert_eq!(definition.mcp_url, "http://fetch.tools.svc:8080/mcp");
        }
        other => panic!("{other:?}"),
    }
    match definitions::update(&db, "dev", typed.id, &url)
        .await
        .unwrap()
    {
        Updated::Done(definition) => assert_eq!(definition.mcp_url, "http://elsewhere:8080/mcp"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        definitions::update(&db, "other", typed.id, &described)
            .await
            .unwrap(),
        Updated::Missing
    ));
    let bad = DefinitionUpdate {
        mcp_url: Some("ftp://x".into()),
        ..Default::default()
    };
    assert!(matches!(
        definitions::update(&db, "dev", typed.id, &bad)
            .await
            .unwrap(),
        Updated::Invalid(_)
    ));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sourced_server_is_reached_where_its_source_says_while_it_s_available(db: PgPool) {
    use crate::definitions::{self, Added, Upstream};
    use crate::sources::{Fake, Sources};
    use axum::http::StatusCode;
    use sloppod_protocol::api::AddOfferedServer;

    let fake = Arc::new(Fake::default());
    fake.set("fetch", Some("http://fetch.tools.svc:8080/mcp"), true, &[]);
    let mut sources = Sources::default();
    sources.register(fake.clone());
    let Added::Done(defined) = definitions::add_offered(
        &db,
        &sources,
        "dev",
        &AddOfferedServer {
            reference: "fake/fetch".into(),
            name: "fetch".into(),
            description: "Fetches web pages".into(),
            credential_id: None,
        },
        None,
    )
    .await
    .unwrap() else {
        panic!("added");
    };
    let grants = vec![definitions::grant(&defined)];
    let upstream = async || {
        definitions::upstream(&db, &sources, "dev", &grants, "fetch")
            .await
            .unwrap()
    };

    assert_eq!(
        upstream().await,
        Ok(Upstream {
            mcp_url: "http://fetch.tools.svc:8080/mcp".into(),
            credential_id: None
        })
    );
    // Moved, it's reached where it is now, looked up for each request.
    fake.set(
        "fetch",
        Some("http://fetch-2.tools.svc:8080/mcp"),
        true,
        &[],
    );
    assert_eq!(
        upstream().await.map(|u| u.mcp_url),
        Ok("http://fetch-2.tools.svc:8080/mcp".into())
    );
    // Not ready, with no address yet, or with one that won't do: unavailable, and the message says why.
    for (url, available, why) in [
        (
            Some("http://fetch-2.tools.svc:8080/mcp"),
            false,
            "isn't ready",
        ),
        (None, true, "isn't ready"),
        (Some("ftp://fetch"), true, "won't do"),
    ] {
        fake.set("fetch", url, available, &[]);
        let Err((status, message)) = upstream().await else {
            panic!("{url:?} {available}");
        };
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            message.contains("unavailable") && message.contains(why),
            "{message}"
        );
        assert!(message.contains("MCPServer tools/fetch"), "{message}");
    }
    // Gone from its source: unavailable too.
    fake.remove("fetch");
    let Err((status, message)) = upstream().await else {
        panic!("gone");
    };
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(message.contains("is gone"), "{message}");
    // And back, it's reached again.
    fake.set("fetch", Some("http://fetch.tools.svc:8080/mcp"), true, &[]);
    assert!(upstream().await.is_ok());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn every_reported_quota_is_listed_with_its_owner(db: PgPool) {
    use crate::quota::{self, Observation};
    let ours = credential(&db, "dev", "claude").await;
    let theirs = credential(&db, "someone", "chatgpt").await;
    credential(&db, "dev", "chatgpt").await;
    let report = Observation {
        banked: None,
        observed_at: Utc::now(),
        limited: false,
        resets_at: None,
        windows: Default::default(),
    };
    quota::store(&db, ours, &report).await.unwrap();
    quota::store(&db, theirs, &report).await.unwrap();
    let mut all: Vec<_> = quota::all(&db, Utc::now())
        .await
        .unwrap()
        .into_iter()
        .map(|(owner, quota)| (owner, quota.credential_id))
        .collect();
    all.sort();
    // Only those reported: the other login has none yet.
    assert_eq!(
        all,
        [("dev".to_owned(), ours), ("someone".to_owned(), theirs)]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_long_parked_session_without_a_final_report_is_checked_once(db: PgPool) {
    use sloppod_protocol::link::Checkout;
    let ids = |rows: Vec<db::SessionRow>| rows.into_iter().map(|s| s.id).collect::<Vec<_>>();
    let to_check = |db: PgPool, quiet_since: DateTime<Utc>| async move {
        ids(db::due_for_archive_check(&db, quiet_since).await.unwrap())
    };
    let due = |db: PgPool, quiet_since: DateTime<Utc>| async move {
        ids(db::due_for_archive(&db, Some(quiet_since), None)
            .await
            .unwrap())
    };
    let clean = || Checkout {
        path: "repo".to_owned(),
        head: Some("abc".to_owned()),
        uncommitted: false,
        unpushed: 0,
        branches: Vec::new(),
        stashes: 0,
    };
    let quiet = |db: PgPool, id: Uuid, days: i64| async move {
        sqlx::query(
            "update sessions set active_at = now() - make_interval(days => $2::int) where id = $1",
        )
        .bind(id)
        .bind(days as i32)
        .execute(&db)
        .await
        .unwrap();
    };
    let since = || Utc::now() - Duration::days(14);

    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    quiet(db.clone(), s, 20).await;
    assert_eq!(to_check(db.clone(), since()).await, [s], "never reported");
    // A clean report that wasn't taken as the pod stopped isn't enough either.
    db::set_checkouts(&db, s, &[clean()], true, false, Utc::now())
        .await
        .unwrap();
    assert_eq!(to_check(db.clone(), since()).await, [s]);
    assert!(due(db.clone(), since()).await.is_empty());
    // Nor is one with a question open: its answer wakes it.
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &serde_json::json!([]))
        .await
        .unwrap();
    assert!(to_check(db.clone(), since()).await.is_empty());
    db::forget_question(&db, question).await.unwrap();
    assert_eq!(to_check(db.clone(), since()).await, [s]);

    // Woken for the check, its quiet counts from before the wake, and it isn't checked again.
    db::begin_archive_check(&db, s).await.unwrap();
    assert!(
        to_check(db.clone(), since()).await.is_empty(),
        "parked still"
    );
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    quiet(db.clone(), s, 0).await;
    assert!(
        db::archive_check_running(&db, Utc::now() - Duration::minutes(10))
            .await
            .unwrap()
    );
    assert_eq!(ids(db::checked_for_archive(&db).await.unwrap()), [s]);
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    db::set_checkouts(&db, s, &[clean()], true, true, Utc::now())
        .await
        .unwrap();
    assert!(
        !db::archive_check_running(&db, Utc::now() - Duration::minutes(10))
            .await
            .unwrap()
    );
    assert!(
        to_check(db.clone(), since()).await.is_empty(),
        "checked once"
    );
    assert_eq!(due(db.clone(), since()).await, [s]);
    // Any other wake makes it active again.
    db::end_archive_quiet(&db, s).await.unwrap();
    assert!(due(db.clone(), since()).await.is_empty());

    // So does a turn during the check.
    let t = session(&db, "dev").await;
    db::set_phase(&db, t, Phase::Parked).await.unwrap();
    quiet(db.clone(), t, 20).await;
    db::begin_archive_check(&db, t).await.unwrap();
    db::set_phase(&db, t, Phase::Working).await.unwrap();
    quiet(db.clone(), t, 0).await;
    db::set_phase(&db, t, Phase::Idle).await.unwrap();
    assert!(db::checked_for_archive(&db).await.unwrap().is_empty());
    db::set_phase(&db, t, Phase::Parked).await.unwrap();
    db::set_checkouts(&db, t, &[clean()], true, true, Utc::now())
        .await
        .unwrap();
    assert!(due(db.clone(), since()).await.is_empty());

    // Not one quiet for less, pinned, or with a final report already.
    let u = session(&db, "dev").await;
    db::set_phase(&db, u, Phase::Parked).await.unwrap();
    quiet(db.clone(), u, 3).await;
    assert!(
        to_check(db.clone(), since()).await.is_empty(),
        "not quiet long enough"
    );
    quiet(db.clone(), u, 20).await;
    db::set_pinned(&db, u, true).await.unwrap();
    assert!(to_check(db.clone(), since()).await.is_empty(), "pinned");
    db::set_pinned(&db, u, false).await.unwrap();
    db::set_checkouts(&db, u, &[clean()], true, true, Utc::now())
        .await
        .unwrap();
    assert!(
        to_check(db.clone(), since()).await.is_empty(),
        "final report"
    );

    // Sessions held after their autopilot run aren't listed, so however many there are, they don't stand in front of
    // one that can be checked.
    let graph = crate::work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = Uuid::now_v7();
    sqlx::query(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at, stopped_at) \
         values ($1, $2, 'dev', $3, now(), now())",
    )
    .bind(run)
    .bind(graph)
    .bind(Uuid::now_v7())
    .execute(&db)
    .await
    .unwrap();
    for _ in 0..12 {
        let held = session(&db, "dev").await;
        db::set_phase(&db, held, Phase::Parked).await.unwrap();
        quiet(db.clone(), held, 30).await;
        sqlx::query("update sessions set autopilot_run = $2 where id = $1")
            .bind(held)
            .bind(run)
            .execute(&db)
            .await
            .unwrap();
    }
    let v = session(&db, "dev").await;
    db::set_phase(&db, v, Phase::Parked).await.unwrap();
    quiet(db.clone(), v, 20).await;
    assert_eq!(to_check(db.clone(), since()).await, [v]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_offered_server_granted_from_the_offer_is_added_only_with_the_grant(db: PgPool) {
    use crate::definitions::{self, Added};
    use crate::sources::{Fake, Sources};

    let fake = Arc::new(Fake::default());
    fake.set("fetch", Some("http://fetch.tools.svc:8080/mcp"), true, &[]);
    fake.set("pages", Some("http://pages.tools.svc:8080/mcp"), true, &[]);
    fake.set(
        "search",
        Some("https://search.example/mcp"),
        true,
        &["X-API-Key"],
    );
    let mut sources = Sources::default();
    sources.register(fake.clone());
    let adopt = |name: &'static str, reference: &'static str| {
        let (db, sources) = (db.clone(), &sources);
        async move {
            definitions::adopt(&db, sources, "dev", name, reference)
                .await
                .unwrap()
        }
    };
    let listed = || async { definitions::list(&db, "dev").await.unwrap() };

    // Working out the grant writes nothing: a request refused for another reason leaves nothing behind.
    let fetch = adopt("fetch", "fake/fetch").await.unwrap();
    assert!(fetch.new);
    assert_eq!(
        fetch.definition.description,
        "The fetch MCP server (MCPServer tools/fetch)"
    );
    assert!(listed().await.is_empty());

    // Adding is all or none: a name taken meanwhile takes back the others.
    let pages = adopt("pages", "fake/pages").await.unwrap();
    definitions::create(
        &db,
        "dev",
        &definitions::NewDefinition {
            name: "pages".into(),
            description: "Typed meanwhile".into(),
            mcp_url: "https://pages.example/mcp".into(),
            credential_id: None,
        },
    )
    .await
    .unwrap();
    let refused = definitions::add_adopted(&db, "dev", &[fetch.clone(), pages])
        .await
        .unwrap();
    assert!(refused.unwrap_err().contains("pages"));
    assert_eq!(
        listed()
            .await
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["pages"]
    );

    // Once added, it follows its object, and later grants find it whatever name they ask for.
    definitions::add_adopted(&db, "dev", std::slice::from_ref(&fetch))
        .await
        .unwrap()
        .unwrap();
    let again = adopt("other", "fake/fetch").await.unwrap();
    assert!(!again.new);
    assert_eq!(again.definition.id, fetch.definition.id);
    assert_eq!(
        again.definition.source.as_ref().unwrap().reference,
        "fake/fetch"
    );

    // One that takes a credential is added in Settings first; one nobody offers can't be; nor a name taken or kept.
    assert!(matches!(
        adopt("search", "fake/search").await,
        Err(Added::Invalid(_))
    ));
    assert!(matches!(
        adopt("gone", "fake/gone").await,
        Err(Added::NotOffered)
    ));
    fake.set("more", Some("http://more.tools.svc:8080/mcp"), true, &[]);
    assert!(matches!(
        adopt("pages", "fake/more").await,
        Err(Added::Taken)
    ));
    assert!(matches!(
        adopt("github", "fake/more").await,
        Err(Added::Invalid(_))
    ));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_asks_for_a_capability_it_lacks_and_gets_it_once_approved(db: PgPool) {
    use sloppod_contracts::ProposalKind;

    let kind =
        crate::proposals::GrantRequest::new(db.clone(), grant_credentials(&db).await, Vec::new());
    let id = session(&db, "dev").await;
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = |args: Value| async { kind.prepare(&context().await, args).await };
    let refused = |e: sloppod_contracts::Error| e.0;

    // What isn't asked for this way.
    let unknown = refused(
        ask(json!({"capability": "teleport", "reason": "r"}))
            .await
            .unwrap_err(),
    );
    assert!(
        unknown.contains("no capability called teleport"),
        "{unknown}"
    );
    let repo = refused(
        ask(json!({"capability": "repo", "reason": "r"}))
            .await
            .unwrap_err(),
    );
    assert!(repo.contains("request_repository"), "{repo}");
    for model in ["model", "endpoint"] {
        let refusal = refused(
            ask(json!({"capability": model, "reason": "r"}))
                .await
                .unwrap_err(),
        );
        assert!(refusal.contains("follows the session's model"), "{refusal}");
    }
    let memory = ask(json!({"capability": "memory", "reason": "r"})).await;
    assert!(memory.is_err());

    // Asked for, and granted as asked once approved.
    let payload = ask(json!({"capability": "packages", "reason": "npm ci", "expires_in": 2}))
        .await
        .unwrap();
    assert_eq!(payload["capability"], "packages");
    assert_eq!(kind.target(&payload).as_deref(), Some("packages"));
    assert!(
        kind.summary(&payload)
            .starts_with("the grant of packages until ")
    );
    // The owner can clear the expiry, but nothing else.
    let forever = kind.edit(&payload, &json!({"expires_at": null})).unwrap();
    assert!(forever["expires_at"].is_null());
    assert!(kind.edit(&payload, &json!({"capability": "docs"})).is_err());
    assert!(
        kind.edit(&payload, &json!({"expires_at": "2000-01-01T00:00:00Z"}))
            .is_err()
    );
    let request = Uuid::now_v7();
    let done = kind
        .execute(&context().await, request, &payload)
        .await
        .unwrap();
    assert_eq!(done["grants_changed"], true);
    assert!(
        done["message"]
            .as_str()
            .unwrap()
            .starts_with("This session now has packages: "),
        "{done}"
    );
    let granted = db::get_session(&db, id).await.unwrap().unwrap().to_api();
    let packages = granted
        .grants
        .iter()
        .find(|g| g.capability == "packages")
        .expect("granted");
    assert!(packages.expires_at.is_some());
    // Carried out again after a restart before its outcome was recorded, it finds the grant it made, and makes no
    // other.
    let again = kind
        .execute(&context().await, request, &payload)
        .await
        .unwrap();
    assert_eq!(again, done);
    let held: Vec<_> = context()
        .await
        .grants
        .into_iter()
        .filter(|g| g.capability == "packages")
        .collect();
    assert_eq!(held.len(), 1);

    // Held already, it's refused when asked for.
    let held = refused(
        ask(json!({"capability": "packages", "reason": "r"}))
            .await
            .unwrap_err(),
    );
    assert!(held.contains("already has packages"), "{held}");
    // Granted between asking and approval, a second request is carried out with nothing to do: the session has what it
    // asked for, and nothing is granted twice.
    let second = kind
        .execute(&context().await, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert_eq!(second["grants_changed"], false, "{second}");
    // The session may have parked waiting on it: it's woken for the outcome.
    assert_eq!(second["wakes"], true, "{second}");
    assert!(
        second["message"]
            .as_str()
            .unwrap()
            .starts_with("Nothing changed: the session already has packages"),
        "{second}"
    );
    let held: Vec<_> = context()
        .await
        .grants
        .into_iter()
        .filter(|g| g.capability == "packages")
        .collect();
    assert_eq!(held.len(), 1);

    // A work graph at a level: held at that level or higher is refused, a lower one is raised in place.
    let graph = crate::work::create_graph(&db, "dev", "plans")
        .await
        .unwrap();
    let theirs = crate::work::create_graph(&db, "other", "theirs")
        .await
        .unwrap();
    let not_theirs = refused(
        ask(json!({"capability": "work", "params": {"graph": theirs.id, "level": "read"}, "reason": "r"}))
            .await
            .unwrap_err(),
    );
    assert!(
        not_theirs.contains("isn't one of your work graphs"),
        "{not_theirs}"
    );
    let read = ask(json!({"capability": "work", "params": {"graph": graph.id, "level": "read"}, "reason": "r"}))
        .await
        .unwrap();
    assert_eq!(kind.summary(&read), "the grant of work on plans at read");
    kind.execute(&context().await, Uuid::now_v7(), &read)
        .await
        .unwrap();
    assert!(
        ask(json!({"capability": "work", "params": {"graph": graph.id, "level": "read"}, "reason": "r"}))
            .await
            .is_err()
    );
    let plan = ask(json!({"capability": "work", "params": {"graph": graph.id, "level": "plan"}, "reason": "r"}))
        .await
        .unwrap();
    kind.execute(&context().await, Uuid::now_v7(), &plan)
        .await
        .unwrap();
    assert_eq!(
        crate::work::agent::granted(&context().await),
        vec![(graph.id, crate::work::agent::Level::Plan)]
    );

    // A standing approval names the capability it approves, and matches requests for that one only.
    assert!(kind.standing_target(None).is_err());
    assert!(kind.standing_target(Some("packages")).is_ok());
    let standing = approval(
        &db,
        "dev",
        "sloppod.grant.request",
        Some("packages"),
        Some(id),
    )
    .await;
    let matches = |target: &'static str| {
        let db = db.clone();
        async move {
            db::matching_standing_approval(&db, "dev", "sloppod.grant.request", Some(target), id)
                .await
                .unwrap()
                .map(|a| a.id)
        }
    };
    assert_eq!(matches("packages").await, Some(standing));
    assert_eq!(matches("docs").await, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn list_grants_says_what_a_session_could_ask_for(db: PgPool) {
    use base64::Engine;

    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let credentials = crate::credentials::Credentials::new(
        db.clone(),
        crate::vault::Vault::from_base64(&key).unwrap(),
    )
    .await
    .unwrap();
    let id = session(&db, "dev").await;
    db::add_grant(&db, id, &sloppod_contracts::Grant::new("docs", json!({})))
        .await
        .unwrap();
    let graph = crate::work::create_graph(&db, "dev", "plans")
        .await
        .unwrap();
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    let lines = crate::grants::requestable_lines(
        &db,
        &credentials,
        &["crates.io".into(), "registry.npmjs.org".into()],
        &sloppod_base::kube_access::KubeAccess::new(Default::default(), None),
        &context,
    )
    .await
    .unwrap();
    let text = lines.join("\n");
    assert!(
        text.contains("- packages: These hosts, reached directly: crates.io, registry.npmjs.org."),
        "{text}"
    );
    assert!(
        text.contains(&format!("\"graph\": \"{}\"", graph.id)),
        "{text}"
    );
    // Not what it holds, what follows its model, or what needs a credential the owner lacks.
    for absent in [
        "- docs:",
        "- model:",
        "- endpoint:",
        "- codex:",
        "- repo:",
        "- memory:",
    ] {
        assert!(!text.contains(absent), "{absent}: {text}");
    }
}

async fn grant_credentials(db: &PgPool) -> Arc<crate::credentials::Credentials> {
    use base64::Engine;

    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    Arc::new(
        crate::credentials::Credentials::new(
            db.clone(),
            crate::vault::Vault::from_base64(&key).unwrap(),
        )
        .await
        .unwrap(),
    )
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_asks_for_a_branch_or_a_pull_requests_head(db: PgPool) {
    use crate::github::names::{MayPush, may_push};
    use sloppod_contracts::{Grant, ProposalKind};

    let credentials = grant_credentials(&db).await;
    let (fake, app) = crate::github::tests::fake_github().await;
    fake.open_pull(640, "renovate/x");
    credentials
        .add_github_client("dev", crate::credentials::GITHUB_APP, json!({}), app)
        .await;
    let kind = crate::proposals::GrantRequest::new(db.clone(), credentials.clone(), Vec::new());
    let id = session(&db, "dev").await;
    db::add_grant(
        &db,
        id,
        &Grant::new(
            "repo",
            json!({"repo": "o/r", "access": "rw", "branch": "sloppod/abcd1234"}),
        ),
    )
    .await
    .unwrap();
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = |params: Value| {
        let (kind, context) = (&kind, &context);
        async move {
            kind.prepare(
                &context().await,
                json!({"capability": "branch", "params": params, "reason": "fix the update"}),
            )
            .await
        }
    };
    let refused = |params: Value| {
        let ask = &ask;
        async move { ask(params).await.expect_err("refused").0 }
    };

    // An open pull request, resolved to its head with what GitHub says of it; what the session says of it is dropped.
    let pull = ask(json!({"repo": "O/R", "pull": 640, "title": "trust me"}))
        .await
        .unwrap();
    assert_eq!(
        pull["params"],
        json!({
            "repo": "o/r", "branch": "renovate/x", "force": false, "pull": 640,
            "title": "Pull request 640", "author": "renovate[bot]", "url": "https://github.com/o/r/pull/640",
        })
    );
    assert_eq!(
        kind.summary(&pull),
        "the grant of branch `renovate/x` on o/r, the head of o/r#640"
    );
    let description = pull["description"].as_str().unwrap();
    assert!(
        description
            .contains("\"Pull request 640\" by renovate[bot] (https://github.com/o/r/pull/640)")
            && description.contains("fast-forwards only"),
        "{description}"
    );
    kind.execute(&context().await, Uuid::now_v7(), &pull)
        .await
        .unwrap();
    assert_eq!(
        may_push(&context().await, "o/r", "renovate/x"),
        Some(MayPush { force: false })
    );

    // Held, it's refused, unless it's asked for again with force-push, which raises it in place.
    assert!(
        refused(json!({"repo": "o/r", "branch": "renovate/x"}))
            .await
            .contains("already has")
    );
    let forced = ask(json!({"repo": "o/r", "branch": "renovate/x", "force": true}))
        .await
        .unwrap();
    assert!(kind.summary(&forced).ends_with(", with force-push"));
    assert!(
        forced["description"]
            .as_str()
            .unwrap()
            .contains("it can rewrite this branch's history")
    );
    kind.execute(&context().await, Uuid::now_v7(), &forced)
        .await
        .unwrap();
    let held: Vec<Grant> = context()
        .await
        .grants
        .into_iter()
        .filter(|g| g.capability == "branch")
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(
        may_push(&context().await, "o/r", "renovate/x"),
        Some(MayPush { force: true })
    );
    assert!(
        refused(json!({"repo": "o/r", "branch": "renovate/x", "force": true}))
            .await
            .contains("already has")
    );

    // A pull request from a granted branch isn't set to merge with it: others push there on GitHub.
    let opening = crate::proposals::PullRequest::new(
        credentials.clone(),
        Arc::new(crate::github::LocalPushes::default()),
    )
    .prepare(
        &context().await,
        json!({"title": "t", "body": "", "head": "renovate/x", "auto_merge": true}),
    )
    .await
    .unwrap_err();
    assert!(opening.0.contains("propose_merge"), "{}", opening.0);
    // Nor when it opens, if an edit asked for it: an open pull request from that branch is reused as it is.
    fake.set_head("renovate/x", "abc1234");
    let opened = crate::proposals::PullRequest::new(
        credentials.clone(),
        Arc::new(crate::github::LocalPushes::default()),
    )
    .execute(
        &context().await,
        Uuid::now_v7(),
        &json!({
            "repo": "o/r", "base": "main", "default_branch": "main", "head": "renovate/x",
            "head_sha": "abc1234", "title": "t", "body": "", "draft": false, "auto_merge": true,
        }),
    )
    .await
    .unwrap();
    assert_eq!(opened["number"], 640);
    assert_eq!(opened["auto_merge"], false);
    assert!(
        opened["message"]
            .as_str()
            .unwrap()
            .contains("propose_merge"),
        "{opened}"
    );
    // Only a person grants a branch: no standing approval covers it.
    assert!(kind.standing_target(Some("branch")).is_err());
    assert!(!kind.standing_approves(&pull) && !kind.standing_approves(&forced));
    // Granted once, however approvals race. A raise is of the grant it was asked against: one revoked meanwhile isn't
    // granted afresh with force-push, nor is one replaced by another grant of the branch.
    let other = Grant::new(
        "branch",
        json!({"repo": "o/r", "branch": "feat/y", "force": false}),
    );
    assert!(db::grant_branch(&db, id, &other, None).await.unwrap());
    assert!(!db::grant_branch(&db, id, &other, None).await.unwrap());
    let raise = ask(json!({"repo": "o/r", "branch": "feat/y", "force": true}))
        .await
        .unwrap();
    assert!(raise["raises"].is_string(), "{raise}");
    let revoke = || async {
        sqlx::query(
            "delete from session_grants where session_id = $1 and params->>'branch' = 'feat/y'",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    };
    // A request is told apart by the grant the session holds when it's prepared, not as the session was read. Revoked
    // after the read, it's a request for the branch afresh, with force-push, which is what its approver sees.
    let stale = context().await;
    let raise_args = json!({"capability": "branch", "params": {"repo": "o/r", "branch": "feat/y", "force": true}, "reason": "r"});
    revoke().await;
    let afresh = kind.prepare(&stale, raise_args.clone()).await.unwrap();
    assert!(afresh["raises"].is_null(), "{afresh}");
    // Revoked and granted again after the read, the raise names the grant there is now, the one it was told apart by.
    assert!(db::grant_branch(&db, id, &other, None).await.unwrap());
    let regranted = kind.prepare(&stale, raise_args).await.unwrap();
    let now: Option<Uuid> = sqlx::query_scalar(
        "select id from session_grants where session_id = $1 and params->>'branch' = 'feat/y'",
    )
    .bind(id)
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(regranted["raises"], json!(now));
    assert_ne!(regranted["raises"], raise["raises"]);
    // Revoked, whether the executor's snapshot is from before or after.
    let before = context().await;
    revoke().await;
    for snapshot in [before, context().await] {
        let gone = kind
            .execute(&snapshot, Uuid::now_v7(), &raise)
            .await
            .unwrap_err();
        assert!(gone.0.contains("revoked, ran out or changed"), "{}", gone.0);
        assert_eq!(may_push(&context().await, "o/r", "feat/y"), None);
    }
    // Granted again just as it was: still not the grant the raise was asked against.
    assert!(db::grant_branch(&db, id, &other, None).await.unwrap());
    let replaced = kind
        .execute(&context().await, Uuid::now_v7(), &raise)
        .await
        .unwrap_err();
    assert!(
        replaced.0.contains("revoked, ran out or changed"),
        "{}",
        replaced.0
    );
    assert_eq!(
        may_push(&context().await, "o/r", "feat/y"),
        Some(MayPush { force: false })
    );
    // A full ref names its branch; no branch is granted under `refs/`, which would read as another branch's full ref.
    let full = ask(json!({"repo": "o/r", "branch": "refs/heads/example"}))
        .await
        .unwrap();
    assert_eq!(full["params"]["branch"], "example");
    assert!(
        refused(json!({"repo": "o/r", "branch": "refs/heads/refs/heads/example"}))
            .await
            .contains("branch")
    );
    // An owner's own capability named `branch`, from before it was built in, doesn't stand in for it.
    sqlx::query(
        "insert into capability_definitions (id, owner, name, description, mcp_url) \
         values ($1, 'dev', 'branch', 'mine', 'http://mcp.example/')",
    )
    .bind(Uuid::now_v7())
    .execute(&db)
    .await
    .unwrap();
    let builtin = ask(json!({"repo": "o/r", "branch": "feat/z"}))
        .await
        .unwrap();
    assert_eq!(builtin["params"]["branch"], "feat/z");

    // What can't be asked for.
    for (params, why) in [
        (
            json!({"repo": "o/other", "branch": "main"}),
            "can't push to",
        ),
        (json!({"repo": "o/other", "pull": 640}), "can't push to"),
        (json!({"repo": "o/r", "branch": "a#b"}), "a branch's name"),
        (
            json!({"repo": "o/r", "branch": "sloppod/abcd1234-fix"}),
            "own branches",
        ),
        (
            json!({"repo": "o/r", "branch": "x", "pull": 640}),
            "not both",
        ),
        (json!({"repo": "o/r"}), "name the `branch`"),
        (json!({"repo": "o/r", "pull": 999}), "couldn't read"),
        (
            json!({"repo": "o/r", "branch": "x", "force": "yes"}),
            "true or false",
        ),
    ] {
        let refusal = refused(params.clone()).await;
        assert!(refusal.contains(why), "{params}: {refusal}");
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn where_a_session_names_its_branches_each_is_asked_for_and_one_sessions(db: PgPool) {
    use crate::github::names::{MayPush, is_own_branch, may_push, writable_repo_params};
    use sloppod_contracts::{Grant, NAMED_BRANCHES, ProposalKind};

    let credentials = grant_credentials(&db).await;
    let (fake, app) = crate::github::tests::fake_github().await;
    fake.set_head("feat/there", "abc1234");
    credentials
        .add_github_client("dev", crate::credentials::GITHUB_APP, json!({}), app)
        .await;
    let kind = crate::proposals::GrantRequest::new(db.clone(), credentials.clone(), Vec::new());
    let (id, other) = (session(&db, "dev").await, session(&db, "dev").await);
    for session in [id, other] {
        let params = writable_repo_params("o/r", session, Some(NAMED_BRANCHES)).unwrap();
        db::add_grant(&db, session, &Grant::new("repo", params))
            .await
            .unwrap();
    }
    let context = |of: Uuid| {
        let db = &db;
        async move { db::get_session(db, of).await.unwrap().unwrap().context() }
    };
    let ask = |of: Uuid, params: Value| {
        let (kind, context) = (&kind, &context);
        async move {
            kind.prepare(
                &context(of).await,
                json!({"capability": "branch", "params": params, "reason": "the feature"}),
            )
            .await
        }
    };

    // Nothing is pushed before a branch is granted, and never a `sloppod/*` one.
    let session_branch = crate::github::names::session_branch(id);
    assert_eq!(may_push(&context(id).await, "o/r", &session_branch), None);
    let refusal = ask(id, json!({"repo": "o/r", "branch": session_branch}))
        .await
        .unwrap_err();
    assert!(
        refusal.0.contains("names its own branches"),
        "{}",
        refusal.0
    );

    // A new branch says so, and once granted it's the session's own work.
    let new = ask(id, json!({"repo": "o/r", "branch": "feat/x"}))
        .await
        .unwrap();
    assert_eq!(new["params"]["exists"], json!(false));
    assert!(
        kind.summary(&new).contains("a new branch"),
        "{}",
        kind.summary(&new)
    );
    kind.execute(&context(id).await, Uuid::now_v7(), &new)
        .await
        .unwrap();
    assert_eq!(
        may_push(&context(id).await, "o/r", "feat/x"),
        Some(MayPush { force: false })
    );
    assert!(is_own_branch(&context(id).await, "o/r", "feat/x"));
    // Raised to force-push, by then it's on GitHub, but it stays the session's own.
    fake.set_head("feat/x", "def5678");
    let forced = ask(
        id,
        json!({"repo": "o/r", "branch": "feat/x", "force": true}),
    )
    .await
    .unwrap();
    assert_eq!(forced["params"]["exists"], json!(false));

    // One that's there already says so, so whoever approves sees they'd push to existing work.
    let there = ask(id, json!({"repo": "o/r", "branch": "feat/there"}))
        .await
        .unwrap();
    assert_eq!(there["params"]["exists"], json!(true));
    assert!(kind.summary(&there).contains("exists already"));

    // Another session can't have a branch this one holds.
    let held = ask(other, json!({"repo": "o/r", "branch": "feat/x"}))
        .await
        .unwrap_err();
    assert!(held.0.contains("held by another session"), "{}", held.0);
    // A session on its session branch there is kept off a branch one naming its branches holds.
    let plain = session(&db, "dev").await;
    let params = writable_repo_params("o/r", plain, None).unwrap();
    db::add_grant(&db, plain, &Grant::new("repo", params))
        .await
        .unwrap();
    let mixed = ask(plain, json!({"repo": "o/r", "branch": "feat/x"}))
        .await
        .unwrap_err();
    assert!(mixed.0.contains("held by another session"), "{}", mixed.0);
    assert!(
        ask(other, json!({"repo": "o/r", "branch": "feat/other"}))
            .await
            .is_ok()
    );

    // Approved as new, a branch created meanwhile isn't granted: the approval didn't show existing work.
    let late = ask(id, json!({"repo": "o/r", "branch": "feat/late"}))
        .await
        .unwrap();
    assert_eq!(late["params"]["exists"], json!(false));
    fake.set_head("feat/late", "0123abc");
    let created = kind
        .execute(&context(id).await, Uuid::now_v7(), &late)
        .await
        .unwrap_err();
    assert!(created.0.contains("was created"), "{}", created.0);

    // A session's parent can be granted the branch its sub-session holds, to propose the work reported on it.
    sqlx::query("update sessions set parent_id = $1 where id = $2")
        .bind(other)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let parent = ask(other, json!({"repo": "o/r", "branch": "feat/x"}))
        .await
        .unwrap();
    assert_eq!(parent["params"]["exists"], json!(true));
    kind.execute(&context(other).await, Uuid::now_v7(), &parent)
        .await
        .unwrap();
    assert_eq!(
        may_push(&context(other).await, "o/r", "feat/x"),
        Some(MayPush { force: false })
    );

    // A branch is held only while its holder can push there: narrowed to read-only, or its repository grant removed,
    // the branch is free for another session.
    let third = session(&db, "dev").await;
    let params = writable_repo_params("o/r", third, Some(NAMED_BRANCHES)).unwrap();
    db::add_grant(&db, third, &Grant::new("repo", params))
        .await
        .unwrap();
    sqlx::query("delete from session_grants where session_id = $1 and capability = 'repo'")
        .bind(other)
        .execute(&db)
        .await
        .unwrap();
    let still = ask(third, json!({"repo": "o/r", "branch": "feat/x"}))
        .await
        .unwrap_err();
    assert!(still.0.contains("held by another session"), "{}", still.0);
    sqlx::query(
        "update session_grants set params = jsonb_set(params, '{access}', '\"ro\"') \
         where session_id = $1 and capability = 'repo'",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    assert!(
        ask(third, json!({"repo": "o/r", "branch": "feat/x"}))
            .await
            .is_ok()
    );

    // An archived session can be woken, so it still holds its branches; once deleted and purged, it doesn't.
    let mine = ask(third, json!({"repo": "o/r", "branch": "feat/y"}))
        .await
        .unwrap();
    kind.execute(&context(third).await, Uuid::now_v7(), &mine)
        .await
        .unwrap();
    let fourth = session(&db, "dev").await;
    let params = writable_repo_params("o/r", fourth, Some(NAMED_BRANCHES)).unwrap();
    db::add_grant(&db, fourth, &Grant::new("repo", params))
        .await
        .unwrap();
    for (step, update) in [
        (
            "archived",
            "update sessions set archived_at = now() where id = $1",
        ),
        (
            "purged",
            "update sessions set deleted_at = now(), purged_at = now() where id = $1",
        ),
    ] {
        sqlx::query(update).bind(third).execute(&db).await.unwrap();
        let asked = ask(fourth, json!({"repo": "o/r", "branch": "feat/y"})).await;
        assert_eq!(asked.is_ok(), step == "purged", "{step}");
    }
}

/// A session asks for a host no capability reaches (#95): approved for it alone, it's a grant of its own; approved for
/// all the owner's sessions, it reaches each of theirs and no one else's; removed, it's refused again. The sessions
/// whose egress follows the owner's hosts are their acting ones.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_asks_for_a_host_for_itself_or_all_its_owners_sessions(db: PgPool) {
    use sloppod_contracts::ProposalKind;

    let reserved = vec!["api.github.com".to_owned(), "github.com".to_owned()];
    let kind = crate::proposals::GrantRequest::new(
        db.clone(),
        grant_credentials(&db).await,
        reserved.clone(),
    );
    let asking = session(&db, "dev").await;
    let sibling = session(&db, "dev").await;
    let parked = session(&db, "dev").await;
    db::set_phase(&db, parked, Phase::Parked).await.unwrap();
    let stranger = session(&db, "other").await;
    let (db, kind, reserved) = (&db, &kind, &reserved);
    let context =
        |id: Uuid| async move { db::get_session(db, id).await.unwrap().unwrap().context() };
    // What each session's pod reaches directly, as the runtime works it out (`lifecycle::direct_hosts`), with
    // crates.io as the deployment's package host.
    let reaches = |id: Uuid| async move {
        let context = context(id).await;
        let owner: Vec<String> = db::owner_hosts(db, &context.owner)
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.host)
            .collect();
        crate::grants::direct_hosts(&context, &["crates.io".to_owned()], &owner, reserved)
    };
    let ask = |host: &str| {
        let args = json!({"capability": "host", "params": {"host": host}, "reason": "cloning"});
        async move { kind.prepare(&context(asking).await, args).await }
    };

    // What isn't a host, or is one the authorizer handles.
    for (host, says) in [
        ("https://git.example.com/x", "not a URL"),
        ("*.example.com", "not a URL, port or pattern"),
        ("10.0.0.1", "an address"),
        ("sloppod.sloppod.svc.cluster.local", "the cluster"),
        ("GitHub.com", "capability of its own"),
        ("", "name the `host`"),
    ] {
        let refusal = ask(host).await.unwrap_err().0;
        assert!(refusal.contains(says), "{host}: {refusal}");
    }

    // For this session, as asked.
    let payload = ask("Git.Example.com.").await.unwrap();
    assert_eq!(payload["params"]["host"], "git.example.com");
    assert_eq!(payload["scope"], "session");
    assert_eq!(kind.target(&payload).as_deref(), Some("host"));
    assert_eq!(
        kind.summary(&payload),
        "the grant of host git.example.com for this session"
    );
    let done = kind
        .execute(&context(asking).await, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert_eq!(done["grants_changed"], true);
    assert!(done["owner_hosts_changed"].is_null());
    assert_eq!(reaches(asking).await, ["git.example.com"]);
    assert!(reaches(sibling).await.is_empty());
    let held = ask("git.example.com").await.unwrap_err().0;
    assert!(held.contains("already reaches git.example.com"), "{held}");

    // For all the owner's sessions, as the owner chose when approving: no expiry, and only `session` or `owner`.
    let payload = kind
        .prepare(
            &context(asking).await,
            json!({"capability": "host", "params": {"host": "forgejo.example.org"}, "reason": "r", "expires_in": 2}),
        )
        .await
        .unwrap();
    assert!(payload["expires_at"].is_string());
    assert!(kind.edit(&payload, &json!({"scope": "everyone"})).is_err());
    let everywhere = kind.edit(&payload, &json!({"scope": "owner"})).unwrap();
    assert!(everywhere["expires_at"].is_null());
    assert_eq!(
        kind.summary(&everywhere),
        "the grant of host forgejo.example.org for all the user's sessions"
    );
    let request = Uuid::now_v7();
    let done = kind
        .execute(&context(asking).await, request, &everywhere)
        .await
        .unwrap();
    assert_eq!(done["owner_hosts_changed"], true);
    assert_eq!(
        db::owner_hosts(db, "dev").await.unwrap()[0].proposal_id,
        Some(request)
    );
    assert_eq!(
        reaches(asking).await,
        ["forgejo.example.org", "git.example.com"]
    );
    assert_eq!(reaches(sibling).await, ["forgejo.example.org"]);
    assert!(reaches(stranger).await.is_empty());
    // Carried out again, it's there already, and that's as good as added.
    kind.execute(&context(asking).await, request, &everywhere)
        .await
        .unwrap();
    // Asked for again by any of the owner's sessions, it's refused: they reach it.
    let again = kind
        .prepare(
            &context(sibling).await,
            json!({"capability": "host", "params": {"host": "forgejo.example.org"}, "reason": "r"}),
        )
        .await
        .unwrap_err()
        .0;
    assert!(again.contains("all their sessions reach"), "{again}");
    // Their acting sessions' egress follows the owner's hosts: not the parked one's, nor anyone else's.
    let mut acting = db::owner_acting_session_ids(db, "dev").await.unwrap();
    acting.sort();
    let mut expected = vec![asking, sibling];
    expected.sort();
    assert_eq!(acting, expected);

    // Removed, it's refused again, but for the session that holds a grant of its own.
    assert!(
        db::remove_owner_host(db, "dev", "forgejo.example.org")
            .await
            .unwrap()
    );
    assert!(reaches(sibling).await.is_empty());
    assert_eq!(reaches(asking).await, ["git.example.com"]);
    assert!(
        !db::remove_owner_host(db, "dev", "forgejo.example.org")
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn kube_access_at_cluster_scope_is_granted_as_approved_and_asked_again_once_its_level_changes(
    db: PgPool,
) {
    use sloppod_base::kube_access::{KubeAccess, Settings};
    use sloppod_contracts::ProposalKind;

    let access = KubeAccess::new(
        Settings {
            levels: vec![("write".into(), "w".into())],
            namespaces: vec!["a".into(), "b".into()],
            cluster: true,
            max_write_hours: 8,
            ..Default::default()
        },
        None,
    );
    let rules =
        json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "delete"]}]});
    access.set_level("write", Some(&rules));
    let kind =
        crate::proposals::GrantRequest::new(db.clone(), grant_credentials(&db).await, Vec::new())
            .with_kube(access.clone());
    let id = session(&db, "dev").await;
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = || async {
        kind.prepare(
            &context().await,
            json!({"capability": "kube", "reason": "r", "params": {"level": "write", "cluster": true}}),
        )
        .await
    };

    // A level that writes at cluster scope is bound in each grantable namespace, and approved as that.
    let payload = ask().await.unwrap();
    assert_eq!(payload["params"]["namespaces"], json!(["a", "b"]));
    assert!(!payload["expires_at"].is_null());
    let done = kind
        .execute(&context().await, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert_eq!(done["grants_changed"], true, "{done}");

    // Held while as approved; once its level's rules change it's suspended, and the same access can be asked again.
    assert!(ask().await.is_err());
    access.set_level(
        "write",
        Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods", "secrets"], "verbs": ["get", "delete"]}]})),
    );
    let again = ask().await.unwrap();
    kind.execute(&context().await, Uuid::now_v7(), &again)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_namespace_is_granted_as_approved_and_its_quota_changed_in_place(db: PgPool) {
    use sloppod_base::kube_access::{KubeAccess, Settings};
    use sloppod_base::namespaces;
    use sloppod_contracts::ProposalKind;

    let offered = namespaces::Settings {
        cluster_role: "sloppod-namespace".into(),
        default: namespaces::Quota::from_spec("cpu=1,memory=1Gi,storage=4Gi,pods=4").unwrap(),
        max: namespaces::Quota::from_spec("cpu=2,memory=2Gi,storage=8Gi,pods=8").unwrap(),
        default_request: json!({}),
        default_limit: json!({}),
    };
    let access = KubeAccess::new(
        Settings {
            own: Some(offered),
            ..Default::default()
        },
        None,
    );
    access.set_level(
        namespaces::LEVEL,
        Some(&json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["create"]}]})),
    );
    let kind =
        crate::proposals::GrantRequest::new(db.clone(), grant_credentials(&db).await, Vec::new())
            .with_kube(access.clone());
    let id = session(&db, "dev").await;
    let context = || async { db::get_session(&db, id).await.unwrap().unwrap().context() };
    let ask = |quota: Value| {
        let kind = &kind;
        async move {
            kind.prepare(
                &context().await,
                json!({"capability": "namespace", "reason": "r", "params": {"quota": quota}}),
            )
            .await
        }
    };
    let live = || async { sloppod_db::kube::live_grants(&db, id).await.unwrap() };

    // A first grant, carried out from the payload as approved: the derived fields are checked again, not refused.
    let first = ask(json!({})).await.unwrap();
    assert!(first["raises"].is_null());
    assert_eq!(
        first["params"]["namespace"],
        namespaces::name(&id.to_string())
    );
    let done = kind
        .execute(&context().await, Uuid::now_v7(), &first)
        .await
        .unwrap();
    assert_eq!(done["grants_changed"], true, "{done}");
    let held = live().await;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].params["quota"]["memory"], "1Gi");
    // Carried out a second time, a first grant finds one held with that quota, makes no other and changes nothing.
    let again = kind
        .execute(&context().await, Uuid::now_v7(), &first)
        .await
        .unwrap();
    assert_eq!(again["grants_changed"], false, "{again}");
    assert_eq!(live().await.len(), 1);

    // More memory changes the same row in place, named by its id.
    let more = ask(json!({"memory": "2Gi"})).await.unwrap();
    assert_eq!(more["raises"], held[0].id.to_string());
    assert_eq!(more["held_quota"]["memory"], "1Gi");
    kind.execute(&context().await, Uuid::now_v7(), &more)
        .await
        .unwrap();
    let now = live().await;
    assert_eq!(now.len(), 1);
    assert_eq!(
        (now[0].id, &now[0].params["quota"]["memory"]),
        (held[0].id, &json!("2Gi"))
    );

    // A change asked against a grant revoked and given again since doesn't move the new one.
    let less = ask(json!({"memory": "1Gi"})).await.unwrap();
    let other = ask(json!({"memory": "1536Mi"})).await.unwrap();
    sqlx::query("delete from session_grants where id = $1")
        .bind(held[0].id)
        .execute(&db)
        .await
        .unwrap();
    kind.execute(&context().await, Uuid::now_v7(), &first)
        .await
        .unwrap();
    let regranted = live().await;
    assert!(
        kind.execute(&context().await, Uuid::now_v7(), &other)
            .await
            .is_err()
    );
    // One asking for the quota the new grant has changes nothing: the session has what it asked for.
    let same = kind
        .execute(&context().await, Uuid::now_v7(), &less)
        .await
        .unwrap();
    assert_eq!(same["grants_changed"], false, "{same}");
    assert_eq!(live().await[0].id, regranted[0].id);
}
