//! Tests of the queries against a real Postgres; `mise run check` provides one through `DATABASE_URL`.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sloppod_protocol::api::{Phase, ProposalStatus, ReviewPolicy, SessionKind};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

use crate::db::{self, NewSessionRow};

async fn session(db: &PgPool, owner: &str) -> Uuid {
    session_of_kind(db, owner, SessionKind::Work).await
}

async fn session_of_kind(db: &PgPool, owner: &str, kind: SessionKind) -> Uuid {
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
            kind,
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

async fn approval(
    db: &PgPool,
    owner: &str,
    kind: &str,
    target: Option<&str>,
    session_id: Option<Uuid>,
) -> Uuid {
    db::insert_standing_approval(
        db,
        db::NewStandingApproval {
            owner,
            kind,
            target,
            session_id,
            edits: &json!({}),
            expires_at: None,
            excluded_paths: &[],
        },
    )
    .await
    .unwrap()
    .id
}

async fn matching(db: &PgPool, owner: &str, target: &str, session_id: Uuid) -> Option<Uuid> {
    db::matching_standing_approval(db, owner, "github.pr.create", Some(target), session_id)
        .await
        .unwrap()
        .map(|a| a.id)
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn standing_approvals_match_on_kind_target_and_session(db: PgPool) {
    let mine = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let scoped = approval(
        &db,
        "dev",
        "github.pr.create",
        Some("bo0tzz/Sloppod"),
        Some(mine),
    )
    .await;
    approval(&db, "dev", "github.issue.create", None, None).await;
    approval(&db, "someone", "github.pr.create", None, None).await;

    assert_eq!(
        matching(&db, "dev", "BO0TZZ/sloppod", mine).await,
        Some(scoped)
    );
    assert_eq!(matching(&db, "dev", "bo0tzz/other", mine).await, None);
    assert_eq!(matching(&db, "dev", "bo0tzz/sloppod", other).await, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_oldest_live_standing_approval_matches(db: PgPool) {
    let s = session(&db, "dev").await;
    let revoked = approval(&db, "dev", "github.pr.create", None, None).await;
    db::insert_standing_approval(
        &db,
        db::NewStandingApproval {
            owner: "dev",
            kind: "github.pr.create",
            target: None,
            session_id: None,
            edits: &json!({}),
            expires_at: Some(Utc::now() - Duration::minutes(1)),
            excluded_paths: &[],
        },
    )
    .await
    .unwrap();
    let live = approval(&db, "dev", "github.pr.create", None, None).await;
    approval(&db, "dev", "github.pr.create", Some("bo0tzz/sloppod"), None).await;

    assert_eq!(
        matching(&db, "dev", "bo0tzz/sloppod", s).await,
        Some(revoked)
    );
    assert!(
        db::revoke_standing_approval(&db, "dev", revoked)
            .await
            .unwrap()
    );
    assert!(
        !db::revoke_standing_approval(&db, "dev", revoked)
            .await
            .unwrap()
    );
    assert_eq!(matching(&db, "dev", "bo0tzz/sloppod", s).await, Some(live));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_approved_proposals_are_resumed(db: PgPool) {
    let s = session(&db, "dev").await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(
            db::insert_proposal(
                &db,
                s,
                "github.issue.create",
                ProposalStatus::Pending,
                &json!({}),
            )
            .await
            .unwrap()
            .id,
        );
    }
    for &id in &ids[..3] {
        db::decide_proposal(&db, id, ProposalStatus::Approved, &json!({}), None, "dev")
            .await
            .unwrap()
            .unwrap();
    }
    db::finish_proposal(
        &db,
        ids[0],
        ProposalStatus::Executed,
        Some(&json!({})),
        None,
    )
    .await
    .unwrap();
    assert!(
        db::decide_proposal(
            &db,
            ids[1],
            ProposalStatus::Rejected,
            &json!({}),
            None,
            "dev"
        )
        .await
        .unwrap()
        .is_none()
    );

    let resumed: Vec<Uuid> = db::approved_proposals(&db)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(resumed, &ids[1..3]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn review_rounds_track_a_proposal(db: PgPool) {
    let author = session(&db, "dev").await;
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    let listed: Vec<Uuid> = db::list_sessions(&db, "dev")
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, [author]);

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
    assert_eq!(
        db::reviewed_proposal(&db, reviewer)
            .await
            .unwrap()
            .map(|p| p.id),
        Some(p)
    );
    assert_eq!(
        db::start_review_round(&db, p, "aaa", None).await.unwrap(),
        1
    );
    assert!(
        db::finish_review_round(
            &db,
            p,
            "changes",
            "Fix it.",
            &json!([{"id": "1.1"}]),
            &json!([])
        )
        .await
        .unwrap()
        .is_some()
    );
    assert!(
        db::finish_review_round(&db, p, "pass", "Again.", &json!([]), &json!([]))
            .await
            .unwrap()
            .is_none()
    );
    let moved = db::move_proposal(
        &db,
        p,
        ProposalStatus::InReview,
        ProposalStatus::ChangesRequested,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(moved.payload, json!({"n": 1}));
    assert!(
        db::move_proposal(
            &db,
            p,
            ProposalStatus::InReview,
            ProposalStatus::Pending,
            None
        )
        .await
        .unwrap()
        .is_none()
    );

    let moved = db::move_proposal(
        &db,
        p,
        ProposalStatus::ChangesRequested,
        ProposalStatus::InReview,
        Some(&json!({"n": 2})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(moved.payload, json!({"n": 2}));
    assert_eq!(
        db::start_review_round(&db, p, "bbb", Some("No."))
            .await
            .unwrap(),
        2
    );
    let rounds = db::reviews(&db, p).await.unwrap();
    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[0].verdict.as_deref(), Some("changes"));
    assert_eq!(rounds[1].replies.as_deref(), Some("No."));
    assert_eq!(rounds[1].verdict, None);

    // Proposals in review can be withdrawn like pending ones.
    assert!(
        db::withdraw_proposal(&db, p, author, None)
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn review_policy_defaults_to_off(db: PgPool) {
    assert_eq!(
        db::user_review(&db, "dev").await.unwrap(),
        ReviewPolicy::Off
    );
    db::set_user_model(&db, "dev", Some("haiku")).await.unwrap();
    db::set_user_review(&db, "dev", ReviewPolicy::Required)
        .await
        .unwrap();
    assert_eq!(
        db::user_review(&db, "dev").await.unwrap(),
        ReviewPolicy::Required
    );
    assert_eq!(
        db::user_model(&db, "dev").await.unwrap().as_deref(),
        Some("haiku")
    );

    let s = session(&db, "dev").await;
    db::set_session_review(&db, s, ReviewPolicy::Required)
        .await
        .unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.review, ReviewPolicy::Required);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn findings_from_before_severities_still_read(db: PgPool) {
    let s = session(&db, "dev").await;
    let p = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::ChangesRequested,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    db::start_review_round(&db, p, "aaa", None).await.unwrap();
    sqlx::query("update reviews set verdict = 'changes', findings = $2 where proposal_id = $1")
        .bind(p)
        .bind(json!([
            {"path": "src/a.rs", "line": 3, "severity": "high", "comment": "Off by one.\nThe last item is skipped."},
            {"severity": "low", "comment": "No test."},
        ]))
        .execute(&db)
        .await
        .unwrap();

    sqlx::raw_sql(
        include_str!("../migrations/0011_review_findings.sql")
            .split_once(";\n")
            .unwrap()
            .1,
    )
    .execute(&db)
    .await
    .unwrap();

    let findings = db::reviews(&db, p).await.unwrap().remove(0).findings;
    assert_eq!(
        findings,
        json!([
            {"id": "1.1", "severity": "p1", "category": "correctness", "title": "Off by one.",
             "explanation": "Off by one.\nThe last item is skipped.", "path": "src/a.rs", "line": 3},
            {"id": "1.2", "severity": "p2", "category": "correctness", "title": "No test.", "explanation": "No test."},
        ])
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_agent_failure_is_news_once_until_the_agent_is_ready(db: PgPool) {
    let s = session(&db, "dev").await;
    db::set_agent_status(&db, s, "cloning").await.unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap().to_api();
    assert_eq!(row.agent_status.as_deref(), Some("cloning"));
    assert!(db::set_agent_error(&db, s, "clone failed").await.unwrap());
    // The next attempt fails the same way: not news, but its status still clears.
    db::set_agent_status(&db, s, "cloning").await.unwrap();
    assert!(!db::set_agent_error(&db, s, "clone failed").await.unwrap());
    let row = db::get_session(&db, s).await.unwrap().unwrap().to_api();
    assert_eq!(row.agent_status, None);
    assert_eq!(row.agent_error.as_deref(), Some("clone failed"));

    db::clear_agent_status(&db, s).await.unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap().to_api();
    assert_eq!((row.agent_status, row.agent_error), (None, None));
    // After a start that worked, the same failure is news again.
    assert!(db::set_agent_error(&db, s, "clone failed").await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn parked_sessions_are_left_alone_on_startup(db: PgPool) {
    let running = session(&db, "dev").await;
    let parked = session(&db, "dev").await;
    let deleted = session(&db, "dev").await;
    db::set_phase(&db, parked, Phase::Parked).await.unwrap();
    db::set_phase(&db, deleted, Phase::Stopped).await.unwrap();
    let active: Vec<Uuid> = db::active_sessions(&db)
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(active, [running]);
    assert_eq!(
        db::get_session(&db, parked).await.unwrap().unwrap().phase(),
        Phase::Parked
    );
    // Their egress policies are swept instead.
    let swept: Vec<Uuid> = db::parked_sessions(&db)
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(swept, [parked]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn finds_proposals_still_with_their_reviewer(db: PgPool) {
    let s = session(&db, "dev").await;
    let mut ids = Vec::new();
    for status in [
        ProposalStatus::InReview,
        ProposalStatus::ChangesRequested,
        ProposalStatus::Pending,
    ] {
        ids.push(
            db::insert_proposal(&db, s, "github.pr.create", status, &json!({}))
                .await
                .unwrap()
                .id,
        );
    }
    let found: Vec<Uuid> = db::proposals_in_review(&db, s)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(found, &ids[..2]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn deleted_sessions_stay_restorable_until_purged(db: PgPool) {
    let kept = session(&db, "dev").await;
    let deleted = session(&db, "dev").await;
    db::mark_deleted(&db, deleted).await.unwrap();
    let listed = |rows: Vec<db::SessionRow>| rows.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(listed(db::list_sessions(&db, "dev").await.unwrap()), [kept]);
    assert_eq!(
        listed(db::deleted_sessions(&db, "dev").await.unwrap()),
        [deleted]
    );
    assert!(
        db::claim_purges(&db, chrono::Duration::days(7))
            .await
            .unwrap()
            .is_empty()
    );

    // Restored, it's back among the sessions and no purge claims it.
    assert!(db::restore(&db, deleted).await.unwrap());
    assert!(!db::restore(&db, deleted).await.unwrap());
    assert!(
        db::claim_purges(&db, chrono::Duration::zero())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        listed(db::list_sessions(&db, "dev").await.unwrap()).len(),
        2
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_purge_claim_wins_over_restoring_and_is_retried_until_done(db: PgPool) {
    let s = session(&db, "dev").await;
    db::mark_deleted(&db, s).await.unwrap();
    let claimed = |rows: Vec<db::SessionRow>| rows.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(
        claimed(
            db::claim_purges(&db, chrono::Duration::zero())
                .await
                .unwrap()
        ),
        [s]
    );

    // Claimed, it can't be restored, and it's no longer offered for restoring.
    assert!(!db::restore(&db, s).await.unwrap());
    assert!(db::deleted_sessions(&db, "dev").await.unwrap().is_empty());

    // Cleanup failed, so the next sweep claims it again; once done, never again.
    assert_eq!(
        claimed(
            db::claim_purges(&db, chrono::Duration::zero())
                .await
                .unwrap()
        ),
        [s]
    );
    db::finish_purge(&db, s).await.unwrap();
    assert!(
        db::claim_purges(&db, chrono::Duration::zero())
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_question_is_kept_until_forgotten(db: PgPool) {
    let s = session(&db, "dev").await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let questions = json!([{"question": "Which?"}]);
    db::save_question(&db, s, first, &questions).await.unwrap();
    db::save_question(&db, s, second, &questions).await.unwrap();
    let asked = db::forget_question(&db, first).await.unwrap();
    assert!(asked.is_some_and(|at| at <= chrono::Utc::now()));
    assert_eq!(db::questions(&db).await.unwrap(), [(s, second, questions)]);
    // Forgotten already: there's nothing to say when it was asked.
    assert_eq!(db::forget_question(&db, first).await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_stretch_goes_from_its_start_or_wake_until_it_ends(db: PgPool) {
    let s = session(&db, "dev").await;
    assert_eq!(db::end_stretch(&db, s).await.unwrap(), None);
    db::begin_stretch(&db, s, "started").await.unwrap();
    // Placed again while it runs, e.g. after a restart: the stretch it's in goes on.
    db::begin_stretch(&db, s, "runtime_restarted")
        .await
        .unwrap();
    let (_, why) = db::end_stretch(&db, s).await.unwrap().unwrap();
    assert_eq!(why, "started");
    assert_eq!(db::end_stretch(&db, s).await.unwrap(), None);
    db::begin_stretch(&db, s, "a message is queued for it")
        .await
        .unwrap();
    let (_, why) = db::end_stretch(&db, s).await.unwrap().unwrap();
    assert_eq!(why, "a message is queued for it");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_queue_is_kept_until_emptied(db: PgPool) {
    let s = session(&db, "dev").await;
    let queue = [json!({"id": null, "blocks": [{"type": "text", "text": "hi"}]})];
    db::save_queue(&db, s, &queue).await.unwrap();
    assert_eq!(db::queues(&db).await.unwrap(), [(s, queue.to_vec())]);
    db::save_queue(&db, s, &[]).await.unwrap();
    assert!(db::queues(&db).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn remembers_messages_taken_back_per_session(db: PgPool) {
    let (s, other) = (session(&db, "dev").await, session(&db, "dev").await);
    let message = Uuid::new_v4();
    assert!(!db::message_removed(&db, s, message).await.unwrap());
    db::remove_message(&db, s, message).await.unwrap();
    db::remove_message(&db, s, message).await.unwrap();
    assert!(db::message_removed(&db, s, message).await.unwrap());
    assert!(!db::message_removed(&db, other, message).await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn finds_stacks_set_to_merge(db: PgPool) {
    let s = session(&db, "dev").await;
    let mut ids = Vec::new();
    for (kind, auto_merge) in [
        ("github.stack.create", true),
        ("github.stack.create", false),
        ("github.pr.create", true),
    ] {
        let id = db::insert_proposal(&db, s, kind, ProposalStatus::Pending, &json!({}))
            .await
            .unwrap()
            .id;
        db::decide_proposal(&db, id, ProposalStatus::Approved, &json!({}), None, "dev")
            .await
            .unwrap()
            .unwrap();
        db::finish_proposal(
            &db,
            id,
            ProposalStatus::Executed,
            Some(&json!({"auto_merge": auto_merge})),
            None,
        )
        .await
        .unwrap();
        ids.push(id);
    }
    let found: Vec<Uuid> = db::merging_stacks(&db)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(found, [ids[0]]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_transcript_reads_a_chunk_at_a_time(db: PgPool) {
    let s = session(&db, "dev").await;
    db::upsert_transcript(&db, s, "b.jsonl", b"0123456789")
        .await
        .unwrap();
    db::upsert_transcript(&db, s, "a.jsonl", b"x")
        .await
        .unwrap();
    assert_eq!(
        db::transcript_lens(&db, s).await.unwrap(),
        [("a.jsonl".to_owned(), 1), ("b.jsonl".to_owned(), 10)]
    );
    assert_eq!(
        db::transcript_len(&db, s, "b.jsonl").await.unwrap(),
        Some(10)
    );
    assert_eq!(db::transcript_len(&db, s, "c.jsonl").await.unwrap(), None);
    let mut read = Vec::new();
    let mut offset = 0;
    loop {
        let chunk = db::transcript_chunk(&db, s, "b.jsonl", offset, 4)
            .await
            .unwrap();
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as i64;
        read.extend(chunk);
    }
    assert_eq!(read, b"0123456789");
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
        db::transcripts(&db, s).await.unwrap(),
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
    db::upsert_transcript(&db, s, "t.jsonl", b"old copy")
        .await
        .unwrap();
    let stored = |db: PgPool| async move { db::transcripts(&db, s).await.unwrap() };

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
    assert!(db::transcript_lens(&db, s).await.unwrap().len() == 1);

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
        db::transcript_lens(&db, s).await.unwrap(),
        [("t.jsonl".to_owned(), 9)]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_log_reads_back_from_its_latest(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let mut seqs = Vec::new();
    for n in 0..5 {
        seqs.push(db::append_event(&db, s, &json!({"n": n})).await.unwrap().0);
        db::append_event(&db, other, &json!({"other": n}))
            .await
            .unwrap();
    }
    let latest = db::events_before(&db, s, i64::MAX, 2).await.unwrap();
    assert_eq!(
        latest.iter().map(|e| e.2["n"].clone()).collect::<Vec<_>>(),
        [json!(3), json!(4)]
    );
    let older = db::events_before(&db, s, latest[0].0, 10).await.unwrap();
    assert_eq!(older.iter().map(|e| e.0).collect::<Vec<_>>(), seqs[..3]);
    assert!(
        db::events_before(&db, s, seqs[0], 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_log_mentions_only_what_its_own_events_hold(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let result = json!({"update": {"content": [{"text": "Shown (clip abc); it stays"}]}});
    db::append_event(&db, s, &result).await.unwrap();
    assert!(db::log_mentions(&db, s, "(clip abc)").await.unwrap());
    assert!(!db::log_mentions(&db, s, "(clip abd)").await.unwrap());
    assert!(!db::log_mentions(&db, other, "(clip abc)").await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_log_has_a_last_event(db: PgPool) {
    let s = session(&db, "dev").await;
    assert_eq!(db::last_event(&db, s).await.unwrap(), 0);
    let seq = db::append_event(&db, s, &json!({})).await.unwrap().0;
    db::append_event(&db, session(&db, "dev").await, &json!({}))
        .await
        .unwrap();
    assert_eq!(db::last_event(&db, s).await.unwrap(), seq);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_log_reads_back_from_after_a_sequence(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let mut seqs = Vec::new();
    for n in 0..3 {
        seqs.push(db::append_event(&db, s, &json!({"n": n})).await.unwrap().0);
        db::append_event(&db, other, &json!({"other": n}))
            .await
            .unwrap();
    }
    // What came after it, in order, and only this session's: the other session's events are numbered in between.
    let after = db::events_after(&db, s, seqs[0], i64::MAX, 10)
        .await
        .unwrap();
    assert_eq!(after.iter().map(|e| e.0).collect::<Vec<_>>(), seqs[1..]);
    // Up to the limit, and with `before` exclusive, as it is everywhere else.
    assert_eq!(
        db::events_after(&db, s, seqs[0], i64::MAX, 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        db::events_after(&db, s, seqs[0], seqs[1], 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A load resumes only from a sequence the log still holds: not one of another session's, and not one that has
    // been dropped from the session's own history (#449).
    assert!(db::has_event(&db, s, seqs[1]).await.unwrap());
    assert!(!db::has_event(&db, other, seqs[0]).await.unwrap());
    sqlx::query("delete from session_events where session_id = $1 and seq <= $2")
        .bind(s)
        .bind(seqs[1])
        .execute(&db)
        .await
        .unwrap();
    assert!(!db::has_event(&db, s, seqs[1]).await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_pull_requests_fingerprint_is_found_by_repository_and_number(db: PgPool) {
    let s = session(&db, "dev").await;
    for (repo, number, fingerprint) in [("O/R", 7, Some("abc")), ("o/r", 8, None)] {
        let id = db::insert_proposal(
            &db,
            s,
            "github.pr.create",
            ProposalStatus::Pending,
            &json!({"repo": repo}),
        )
        .await
        .unwrap()
        .id;
        db::decide_proposal(
            &db,
            id,
            ProposalStatus::Approved,
            &json!({"repo": repo}),
            None,
            "dev",
        )
        .await
        .unwrap()
        .unwrap();
        let mut result = json!({"number": number, "auto_merge": true});
        if let Some(fingerprint) = fingerprint {
            result["fingerprint"] = json!(fingerprint);
        }
        db::finish_proposal(&db, id, ProposalStatus::Executed, Some(&result), None)
            .await
            .unwrap();
    }
    assert_eq!(
        db::pull_fingerprint(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("abc")
    );
    assert_eq!(db::pull_fingerprint(&db, "o/r", 8).await.unwrap(), None);
    assert_eq!(db::pull_fingerprint(&db, "o/other", 7).await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_a_live_session_acts(db: PgPool) {
    use sloppod_protocol::api::Phase;

    let s = session(&db, "dev").await;
    let row = || async { db::get_session(&db, s).await.unwrap().unwrap() };
    assert_eq!(row().await.not_acting(), None);
    for (phase, why) in [(Phase::Parked, "parked"), (Phase::Stopped, "stopped")] {
        db::set_phase(&db, s, phase).await.unwrap();
        assert_eq!(row().await.not_acting(), Some(why));
    }
    let deleted = session(&db, "dev").await;
    db::mark_deleted(&db, deleted).await.unwrap();
    let row = db::get_session(&db, deleted).await.unwrap().unwrap();
    assert_eq!(row.not_acting(), Some("deleted"));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_pull_requests_sloppod_opened_are_watched_until_they_close(db: PgPool) {
    use sloppod_protocol::api::Phase;

    let s = session(&db, "dev").await;
    let stopped = session(&db, "dev").await;
    let executed =
        |session, kind: &'static str, payload: serde_json::Value, result: serde_json::Value| {
            let db = db.clone();
            async move {
                let id = db::insert_proposal(&db, session, kind, ProposalStatus::Pending, &payload)
                    .await
                    .unwrap()
                    .id;
                db::decide_proposal(&db, id, ProposalStatus::Approved, &payload, None, "dev")
                    .await
                    .unwrap()
                    .unwrap();
                db::finish_proposal(&db, id, ProposalStatus::Executed, Some(&result), None)
                    .await
                    .unwrap();
            }
        };
    executed(
        s,
        "github.pr.create",
        json!({"repo": "O/R"}),
        json!({"number": 1}),
    )
    .await;
    executed(
        s,
        "github.stack.create",
        json!({"repo": "o/r"}),
        json!({"pull_requests": [{"number": 2}, {"number": 3}]}),
    )
    .await;
    executed(
        stopped,
        "github.pr.create",
        json!({"repo": "o/r"}),
        json!({"number": 4}),
    )
    .await;
    db::set_phase(&db, stopped, Phase::Stopped).await.unwrap();

    let numbers = |pulls: Vec<db::WatchedPull>| pulls.iter().map(|p| p.number).collect::<Vec<_>>();
    let watched = db::watched_pulls(&db).await.unwrap();
    assert!(
        watched
            .iter()
            .all(|p| p.repo == "o/r" && p.observed.is_none())
    );
    assert_eq!(numbers(watched), [1, 2, 3]);

    db::save_pull_watch(
        &db,
        "o/r",
        1,
        s,
        &json!({"state": "OPEN", "checks": "SUCCESS"}),
    )
    .await
    .unwrap();
    db::save_pull_watch(&db, "o/r", 2, s, &json!({"state": "MERGED"}))
        .await
        .unwrap();
    let watched = db::watched_pulls(&db).await.unwrap();
    assert_eq!(watched[0].observed.as_ref().unwrap()["checks"], "SUCCESS");
    assert_eq!(
        numbers(watched),
        [1, 3],
        "a merged one isn't watched any more"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_tree_counts_its_running_sub_sessions_at_any_depth(db: PgPool) {
    let root = session(&db, "alice").await;
    let child = session(&db, "alice").await;
    let grandchild = session(&db, "alice").await;
    let parked = session(&db, "alice").await;
    let elsewhere = session(&db, "alice").await;
    db::set_parent(&db, child, root).await.unwrap();
    db::set_parent(&db, grandchild, child).await.unwrap();
    db::set_parent(&db, parked, root).await.unwrap();
    db::set_phase(&db, parked, Phase::Parked).await.unwrap();

    // The same count from anywhere in the tree; the root itself and other trees don't count.
    for member in [root, child, grandchild] {
        assert_eq!(db::running_in_tree(&db, member).await.unwrap(), 2);
    }
    assert_eq!(db::running_in_tree(&db, elsewhere).await.unwrap(), 0);
    let children: Vec<Uuid> = db::children(&db, root)
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(children, [child, parked]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_owner_has_one_utility_session_that_isnt_listed(db: PgPool) {
    use sloppod_protocol::api::Phase;

    assert!(db::utility_session(&db, "dev").await.unwrap().is_none());
    let utility = session_of_kind(&db, "dev", SessionKind::Utility).await;
    session_of_kind(&db, "other", SessionKind::Work).await;
    assert_eq!(
        db::utility_session(&db, "dev").await.unwrap().map(|s| s.id),
        Some(utility)
    );
    assert!(db::utility_session(&db, "other").await.unwrap().is_none());
    // Not among the owner's sessions in the UI.
    assert!(db::list_sessions(&db, "dev").await.unwrap().is_empty());
    assert_eq!(db::utility_sessions(&db).await.unwrap().len(), 1);
    // A stopped one is no longer theirs to use.
    db::set_phase(&db, utility, Phase::Stopped).await.unwrap();
    assert!(db::utility_session(&db, "dev").await.unwrap().is_none());
    assert!(db::utility_sessions(&db).await.unwrap().is_empty());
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
async fn the_subsessions_grant_is_backfilled_for_top_level_sessions(db: PgPool) {
    // Sessions that existed before the migration: a top-level work session, a sub-session, a reviewer, a utility
    // session and a deleted top-level one.
    let top = session(&db, "alice").await;
    let child = session(&db, "alice").await;
    db::set_parent(&db, child, top).await.unwrap();
    let review = session_of_kind(&db, "alice", SessionKind::Review).await;
    let utility = session_of_kind(&db, "alice", SessionKind::Utility).await;
    let deleted = session(&db, "alice").await;
    db::mark_deleted(&db, deleted).await.unwrap();

    // The migrator already ran it on an empty database; run it again over the sessions above.
    sqlx::raw_sql(include_str!("../migrations/0047_subsessions_grant.sql"))
        .execute(&db)
        .await
        .unwrap();

    async fn grant(db: &PgPool, id: Uuid) -> Option<Value> {
        sqlx::query_scalar(
            "select params from session_grants where session_id = $1 and capability = 'subsessions'",
        )
        .bind(id)
        .fetch_optional(db)
        .await
        .unwrap()
    }
    // The same shape the starting set writes: no params.
    assert_eq!(grant(&db, top).await, Some(json!({})));
    assert_eq!(grant(&db, child).await, None);
    assert_eq!(grant(&db, review).await, None);
    assert_eq!(grant(&db, utility).await, None);
    assert_eq!(grant(&db, deleted).await, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_first_message_is_its_task(db: PgPool) {
    let id = session(&db, "alice").await;
    assert_eq!(db::first_message(&db, id).await.unwrap(), None);
    let message = |text: &str| json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": text}});
    db::append_event(
        &db,
        id,
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}),
    )
    .await
    .unwrap();
    db::append_event(&db, id, &message("Fix the build."))
        .await
        .unwrap();
    db::append_event(&db, id, &message("Also the docs."))
        .await
        .unwrap();
    assert_eq!(
        db::first_message(&db, id).await.unwrap().as_deref(),
        Some("Fix the build.")
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn descendants_are_found_below_deleted_ones(db: PgPool) {
    // A → B → C, with B deleted and C restored on its own.
    let a = session(&db, "alice").await;
    let b = session(&db, "alice").await;
    let c = session(&db, "alice").await;
    db::set_parent(&db, b, a).await.unwrap();
    db::set_parent(&db, c, b).await.unwrap();
    db::mark_deleted(&db, b).await.unwrap();
    let ids = |rows: Vec<db::SessionRow>| rows.iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(db::descendants(&db, a).await.unwrap()), [c]);
    assert!(db::descendants(&db, c).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_descendants_are_its_whole_subtree(db: PgPool) {
    // What `list_sessions` shows a parent: its grandchildren too, each with the parent it hangs from (#495).
    let root = session(&db, "alice").await;
    let child = session(&db, "alice").await;
    let grandchild = session(&db, "alice").await;
    db::set_parent(&db, child, root).await.unwrap();
    db::set_parent(&db, grandchild, child).await.unwrap();
    let rows = db::descendants(&db, root).await.unwrap();
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, [child, grandchild]);
    assert_eq!(rows[1].parent_id, Some(child));
    // A child sees its own subtree, not its parent or siblings.
    assert_eq!(
        db::descendants(&db, child)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [grandchild]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_below_a_deleted_one_is_in_a_deleted_line(db: PgPool) {
    // What stops a sub-session spawning a child while its tree is being deleted.
    let a = session(&db, "alice").await;
    let b = session(&db, "alice").await;
    let c = session(&db, "alice").await;
    db::set_parent(&db, b, a).await.unwrap();
    db::set_parent(&db, c, b).await.unwrap();
    assert!(!db::deleted_in_line(&db, c).await.unwrap());
    db::mark_deleted(&db, a).await.unwrap();
    for member in [a, b, c] {
        assert!(db::deleted_in_line(&db, member).await.unwrap());
    }
}

async fn credential(db: &PgPool, owner: &str, kind: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into credentials (id, owner, kind, name, secret, is_default) values ($1, $2, $3, $3, '\\x00', true)",
    )
    .bind(id)
    .bind(owner)
    .bind(kind)
    .execute(db)
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_turn_s_limit_never_hides_a_reported_reset(db: PgPool) {
    use crate::quota::{self, Observation};
    let failed_at = Utc::now();
    // Claude Code reported the limit, with a reset hours away, just before the turn failed on it.
    let report = Observation {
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
    assert!(!quota::mark_limited(&db, first, failed_at).await.unwrap());
    let kept = reset(quota::for_credential(&db, first, failed_at).await.unwrap());
    assert!(kept > failed_at + Duration::hours(4), "{kept}");
    // Stored after it, it replaces the guess.
    let second = credential(&db, "other", "claude").await;
    assert!(quota::mark_limited(&db, second, failed_at).await.unwrap());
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
    };
    let first = Utc::now() - Duration::minutes(10);
    let both = Observation {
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

#[sqlx::test]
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

#[sqlx::test]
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
async fn a_users_timezone_is_kept_and_utc_without_one(db: PgPool) {
    assert_eq!(db::user_timezone(&db, "dev").await.unwrap(), None);
    assert_eq!(db::user_zone(&db, "dev").await.unwrap(), chrono_tz::UTC);
    db::set_user_review(&db, "dev", ReviewPolicy::Required)
        .await
        .unwrap();
    db::set_user_timezone(&db, "dev", "Europe/Amsterdam")
        .await
        .unwrap();
    assert_eq!(
        db::user_timezone(&db, "dev").await.unwrap().as_deref(),
        Some("Europe/Amsterdam")
    );
    assert_eq!(
        db::user_zone(&db, "dev").await.unwrap(),
        chrono_tz::Europe::Amsterdam
    );
    // Setting it leaves the user's other settings alone.
    assert_eq!(
        db::user_review(&db, "dev").await.unwrap(),
        ReviewPolicy::Required
    );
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

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_repository_grant_switches_to_the_owner_s_token_and_back(db: PgPool) {
    use sloppod_contracts::Grant;

    let id = session(&db, "dev").await;
    db::add_grant(
        &db,
        id,
        &Grant::new(
            "repo",
            json!({"repo": "Dev/App", "access": "rw", "branch": "sloppod/x"}),
        ),
    )
    .await
    .unwrap();
    assert!(
        db::set_repo_credential(&db, id, "dev/app", Some(("c1", "dev")))
            .await
            .unwrap()
    );
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert_eq!(context.repo_credential("dev/app"), Some("c1"));
    assert_eq!(
        crate::grants::describe(&context.grants[0]),
        "Dev/App: read, and push the session branch `sloppod/x` and branches named after it, as dev (the user's own \
         GitHub token)."
    );
    assert_eq!(
        context.writable_repo_for("dev/app").map(|g| g.branch),
        Some("sloppod/x")
    );

    assert!(
        db::set_repo_credential(&db, id, "dev/app", None)
            .await
            .unwrap()
    );
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert_eq!(context.repo_credential("dev/app"), None);
    assert!(
        !db::set_repo_credential(&db, id, "dev/other", None)
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sub_session_s_copy_of_a_grant_runs_out_with_it(db: PgPool) {
    use sloppod_contracts::Grant;

    // A parent's grant that runs out, as a sub-session gets it (its expiry travels with it).
    let parent = session(&db, "dev").await;
    let soon = Utc::now() + Duration::hours(1);
    db::grant(&db, parent, &Grant::new("packages", json!({})), Some(soon))
        .await
        .unwrap();
    let inherited = db::get_session(&db, parent)
        .await
        .unwrap()
        .unwrap()
        .grants();
    assert!(inherited[0].expires_at.is_some());
    let child = Uuid::now_v7();
    db::insert_session(
        &db,
        NewSessionRow {
            id: child,
            owner: "dev",
            title: "child",
            custom_title: false,
            pending_prompt: "",
            agent: "claude-code",
            kind: SessionKind::Work,
            review: ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &inherited,
        },
    )
    .await
    .unwrap();
    let row = db::get_session(&db, child).await.unwrap().unwrap();
    let expires = row.to_api().grants[0].expires_at.clone().unwrap();
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(&expires)
            .unwrap()
            .timestamp(),
        soon.timestamp()
    );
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
async fn a_session_s_turns_start_at_messages_not_steered_in(db: PgPool) {
    let id = session(&db, "dev").await;
    let user = |message: &str, steering: bool| {
        let mut update = json!({"sessionUpdate": "user_message_chunk", "messageId": message,
                                "content": {"type": "text", "text": "hi"}});
        if steering {
            update["_meta"] = json!({"sloppod": {"steering": true}});
        }
        update
    };
    let agent =
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}});
    for update in [
        user("a", false),
        user("a", false),
        agent.clone(),
        user("s", true),
        agent.clone(),
        user("b", false),
        agent,
    ] {
        db::append_event(&db, id, &update).await.unwrap();
    }
    let turns = db::turn_starts(&db, id).await.unwrap();
    let ids: Vec<&str> = turns.iter().map(|t| t.2.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    let first = db::events_between(&db, id, turns[0].0, Some(turns[1].0))
        .await
        .unwrap();
    assert_eq!(
        first.len(),
        5,
        "the first turn, the steered message in it included"
    );
    let last = db::events_between(&db, id, turns[1].0, None).await.unwrap();
    assert_eq!(last.len(), 2);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn finds_proposals_waiting_on_a_decision_their_author_or_a_review(db: PgPool) {
    let s = session(&db, "dev").await;
    let mut ids = Vec::new();
    for status in [
        ProposalStatus::Pending,
        ProposalStatus::ChangesRequested,
        ProposalStatus::InReview,
        ProposalStatus::Approved,
    ] {
        ids.push(
            db::insert_proposal(&db, s, "github.pr.create", status, &json!({}))
                .await
                .unwrap()
                .id,
        );
    }
    let gone = session(&db, "dev").await;
    db::insert_proposal(
        &db,
        gone,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap();
    db::mark_deleted(&db, gone).await.unwrap();
    let found: Vec<Uuid> = db::undecided_proposals(&db)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(found, &ids[..3]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_sub_session_model_is_a_setting_of_its_own(db: PgPool) {
    assert_eq!(db::user_sub_session_model(&db, "dev").await.unwrap(), None);
    db::set_user_model(&db, "dev", Some("opus")).await.unwrap();
    db::set_user_sub_session_model(&db, "dev", Some("haiku"))
        .await
        .unwrap();
    assert_eq!(
        db::user_sub_session_model(&db, "dev")
            .await
            .unwrap()
            .as_deref(),
        Some("haiku")
    );
    assert_eq!(
        db::user_model(&db, "dev").await.unwrap().as_deref(),
        Some("opus")
    );
    db::set_user_sub_session_model(&db, "dev", None)
        .await
        .unwrap();
    assert_eq!(db::user_sub_session_model(&db, "dev").await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_user_keeps_their_own_instructions(db: PgPool) {
    assert_eq!(db::user_instructions(&db, "dev").await.unwrap(), None);
    db::set_user_model(&db, "dev", Some("opus")).await.unwrap();
    db::set_user_instructions(&db, "dev", Some("Clone into $TMPDIR."))
        .await
        .unwrap();
    assert_eq!(
        db::user_instructions(&db, "dev").await.unwrap().as_deref(),
        Some("Clone into $TMPDIR.")
    );
    assert_eq!(
        db::user_model(&db, "dev").await.unwrap().as_deref(),
        Some("opus")
    );
    assert_eq!(db::user_instructions(&db, "ada").await.unwrap(), None);
    db::set_user_instructions(&db, "dev", None).await.unwrap();
    assert_eq!(db::user_instructions(&db, "dev").await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_remembers_the_image_it_was_asked_to_make_room_for(db: PgPool) {
    let id = session(&db, "dev").await;
    let s = db::get_session(&db, id).await.unwrap().unwrap();
    assert_eq!(s.image_nudged, None);
    db::set_image_nudged(&db, id, "session:new").await.unwrap();
    let s = db::get_session(&db, id).await.unwrap().unwrap();
    assert_eq!(s.image_nudged.as_deref(), Some("session:new"));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn every_reported_quota_is_listed_with_its_owner(db: PgPool) {
    use crate::quota::{self, Observation};
    let ours = credential(&db, "dev", "claude").await;
    let theirs = credential(&db, "someone", "chatgpt").await;
    credential(&db, "dev", "chatgpt").await;
    let report = Observation {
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
async fn review_sessions_left_up_with_nothing_to_review_are_found_to_park(db: PgPool) {
    let author = session(&db, "dev").await;
    let reviewer = |phase: Phase| {
        let db = db.clone();
        async move {
            let id = session_of_kind(&db, "dev", SessionKind::Review).await;
            db::set_phase(&db, id, phase).await.unwrap();
            sqlx::query("update sessions set active_at = now() - interval '1 hour' where id = $1")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            id
        }
    };
    let reviewed = |reviewer: Uuid, kind: &'static str, status: ProposalStatus| {
        let db = db.clone();
        async move {
            let proposal = db::insert_proposal(&db, author, kind, status, &json!({}))
                .await
                .unwrap();
            db::set_review_session(&db, proposal.id, reviewer)
                .await
                .unwrap();
        }
    };

    // Kept after its report passed, but its park was lost (or undone): idle, its report long carried out.
    let kept = reviewer(Phase::Idle).await;
    reviewed(kept, "sloppod.session.report", ProposalStatus::Executed).await;
    // Waiting on its author's fixes, with the park meant for between rounds lost the same way.
    let between = reviewer(Phase::Idle).await;
    reviewed(
        between,
        "github.pr.create",
        ProposalStatus::ChangesRequested,
    )
    .await;
    // Reviewing now, even if it's idle for a moment.
    let reviewing = reviewer(Phase::Idle).await;
    reviewed(
        reviewing,
        "sloppod.session.report",
        ProposalStatus::Executed,
    )
    .await;
    reviewed(reviewing, "github.pr.create", ProposalStatus::InReview).await;
    // Parked already, or busy.
    let parked = reviewer(Phase::Parked).await;
    reviewed(parked, "sloppod.session.report", ProposalStatus::Executed).await;
    let working = reviewer(Phase::Working).await;
    reviewed(working, "github.pr.create", ProposalStatus::Pending).await;
    // Just finished: its own park still has time.
    let recent = reviewer(Phase::Idle).await;
    sqlx::query("update sessions set active_at = now() where id = $1")
        .bind(recent)
        .execute(&db)
        .await
        .unwrap();
    // A work session is never one of them.
    db::set_phase(&db, author, Phase::Idle).await.unwrap();

    let quiet_since = Utc::now() - Duration::minutes(12);
    let parkable = || async {
        db::reviewers_to_park(&db, quiet_since)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    };
    let found = parkable().await;
    // With when each was last active, which tells one stuck on a command (`reviews::settle_reviewers`).
    let active = db::reviewers_to_park(&db, quiet_since).await.unwrap();
    assert!(
        active
            .iter()
            .any(|(id, at)| *id == kept && Utc::now() - *at > Duration::minutes(59))
    );
    assert!(found.contains(&kept), "a kept reviewer whose park was lost");
    assert!(
        found.contains(&between),
        "a reviewer waiting between rounds"
    );
    for (other, why) in [
        (reviewing, "reviewing"),
        (parked, "parked"),
        (working, "working"),
        (recent, "recently active"),
        (author, "a work session"),
    ] {
        assert!(!found.contains(&other), "{why}");
    }
    assert!(db::reviewing(&db, reviewing).await.unwrap());
    assert!(!db::reviewing(&db, between).await.unwrap());

    // Retired a while ago and not removed: its pod is still up. Retired just now, its removal still has time; deleted
    // by its owner (restorable), or removed already, it's not one either.
    assert!(db::retire_reviewer(&db, kept).await.unwrap());
    sqlx::query("update sessions set deleted_at = now() - interval '1 hour' where id = $1")
        .bind(kept)
        .execute(&db)
        .await
        .unwrap();
    assert!(db::retire_reviewer(&db, recent).await.unwrap());
    let restorable = reviewer(Phase::Idle).await;
    sqlx::query("update sessions set deleted_at = now() - interval '1 hour' where id = $1")
        .bind(restorable)
        .execute(&db)
        .await
        .unwrap();
    let ids = |rows: Vec<db::SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    let retired = ids(db::retired_reviewers(&db, quiet_since).await.unwrap());
    assert_eq!(retired, [kept]);
    assert!(!parkable().await.contains(&kept), "it's retired, not kept");
    db::finish_purge(&db, kept).await.unwrap();
    assert!(
        db::retired_reviewers(&db, quiet_since)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn highlights_stay_open_until_marked_seen(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 0);

    let first = db::insert_highlight(&db, s, "It's done: https://example.com/pull/1")
        .await
        .unwrap();
    let second = db::insert_highlight(&db, s, "Re-run the job")
        .await
        .unwrap();
    db::insert_highlight(&db, other, "Another session's")
        .await
        .unwrap();
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 2);
    assert_eq!(db::open_highlights(&db, other).await.unwrap(), 1);

    // Marked seen, it's no longer open but still listed, in order, with when. The one highlight that was open is the
    // one the agent hears about (#462).
    let seen = match db::mark_highlight_seen(&db, s, first.id).await.unwrap() {
        db::Marked::Seen(row) => row,
        _ => panic!("marking an open highlight seen is the change the agent hears about"),
    };
    assert!(seen.seen_at.is_some());
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 1);
    let listed = db::list_highlights(&db, s).await.unwrap();
    assert_eq!(
        listed.iter().map(|h| h.id).collect::<Vec<_>>(),
        [first.id, second.id]
    );
    assert!(listed[0].seen_at.is_some() && listed[1].seen_at.is_none());

    // Marking it again keeps when it was first seen, and is not a second thing the agent hears about; another
    // session's highlight isn't this one's to mark.
    let again = match db::mark_highlight_seen(&db, s, first.id).await.unwrap() {
        db::Marked::AlreadySeen(row) => row,
        _ => panic!("marking a seen highlight again changes nothing"),
    };
    assert_eq!(again.seen_at, seen.seen_at);
    assert!(matches!(
        db::mark_highlight_seen(&db, other, second.id)
            .await
            .unwrap(),
        db::Marked::NotFound
    ));
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_agent_takes_back_a_highlight_the_user_has_not_seen(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let wrong = db::insert_highlight(&db, s, "Merge pull request 12")
        .await
        .unwrap();
    let seen = db::insert_highlight(&db, s, "Re-run the job")
        .await
        .unwrap();
    db::mark_highlight_seen(&db, s, seen.id).await.unwrap();
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 1);

    // Another session's highlight isn't this one's to retract.
    assert!(matches!(
        db::retract_highlight(&db, other, wrong.id, "no")
            .await
            .unwrap(),
        db::Retraction::NotFound
    ));
    // The user saw this one: too late.
    assert!(matches!(
        db::retract_highlight(&db, s, seen.id, "wrong")
            .await
            .unwrap(),
        db::Retraction::Seen
    ));

    let retracted = match db::retract_highlight(&db, s, wrong.id, "It was pull request 21")
        .await
        .unwrap()
    {
        db::Retraction::Retracted(row) => row,
        _ => panic!("an open highlight can be retracted"),
    };
    assert!(retracted.retracted_at.is_some());
    assert_eq!(
        retracted.retraction_reason.as_deref(),
        Some("It was pull request 21")
    );
    // It's no longer open, still listed with why, and retracting again says so.
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 0);
    let listed = db::list_highlights(&db, s).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[0].retraction_reason.as_deref(),
        Some("It was pull request 21")
    );
    assert!(matches!(
        db::retract_highlight(&db, s, wrong.id, "again")
            .await
            .unwrap(),
        db::Retraction::AlreadyRetracted
    ));
    // Seen after the fact doesn't reopen or mark it: it was taken back, and the request says so rather than telling
    // the agent the user has seen a highlight it never saw (#462).
    let after = match db::mark_highlight_seen(&db, s, wrong.id).await.unwrap() {
        db::Marked::Retracted(row) => row,
        _ => panic!("a retracted highlight isn't the user's to mark seen"),
    };
    assert!(after.seen_at.is_none() && after.retracted_at.is_some());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_snoozed_highlight_stops_counting_as_waiting_until_its_time(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let later = db::insert_highlight(&db, s, "Re-run the job")
        .await
        .unwrap();
    let now = db::insert_highlight(&db, s, "Anytime").await.unwrap();
    db::insert_highlight(&db, other, "Another session's")
        .await
        .unwrap();
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 2);

    // Put off until later: it stops counting, and the row says until when.
    let snoozed = db::snooze_highlight(&db, s, later.id, Utc::now() + Duration::hours(2))
        .await
        .unwrap()
        .expect("the session's open highlight");
    assert!(snoozed.snoozed_until.is_some());
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 1);
    assert_eq!(db::open_highlights(&db, other).await.unwrap(), 1);

    // Its time passed (the runtime hasn't run its check yet): it counts again on its own.
    db::snooze_highlight(&db, s, later.id, Utc::now() - Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 2);

    // Seen or taken back isn't the user's to snooze, and neither is another session's highlight.
    db::mark_highlight_seen(&db, s, now.id).await.unwrap();
    assert!(
        db::snooze_highlight(&db, s, now.id, Utc::now() + Duration::hours(1))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db::snooze_highlight(&db, other, later.id, Utc::now() + Duration::hours(1))
            .await
            .unwrap()
            .is_none()
    );
    let retracted = db::insert_highlight(&db, s, "Wrong").await.unwrap();
    db::retract_highlight(&db, s, retracted.id, "wrong")
        .await
        .unwrap();
    assert!(
        db::snooze_highlight(&db, s, retracted.id, Utc::now() + Duration::hours(1))
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_highlight_whose_snooze_has_run_out_comes_back(db: PgPool) {
    let s = session(&db, "dev").await;
    let due = db::insert_highlight(&db, s, "Re-run the job")
        .await
        .unwrap();
    let later = db::insert_highlight(&db, s, "Review the draft")
        .await
        .unwrap();
    db::snooze_highlight(&db, s, due.id, Utc::now() - Duration::minutes(1))
        .await
        .unwrap();
    db::snooze_highlight(&db, s, later.id, Utc::now() + Duration::hours(2))
        .await
        .unwrap();

    // Only the one whose time has passed comes back, and its snooze is cleared, so the UIs are told it's waiting again.
    let woken = db::due_highlights(&db).await.unwrap();
    assert_eq!(
        woken.iter().map(|h| h.id).collect::<Vec<_>>(),
        [due.id],
        "the one still put off stays so"
    );
    assert!(woken[0].snoozed_until.is_none());
    // The list shows it too: the one that came back has no time, the other keeps its.
    let listed = db::list_highlights(&db, s).await.unwrap();
    let snooze_of = |id: Uuid| {
        listed
            .iter()
            .find(|h| h.id == id)
            .expect("listed")
            .snoozed_until
    };
    assert!(snooze_of(due.id).is_none());
    assert!(snooze_of(later.id).is_some());
    // Nothing left due: the check does nothing until another time passes.
    assert!(db::due_highlights(&db).await.unwrap().is_empty());

    // A highlight the user has seen, or the agent took back, isn't brought back.
    let seen = db::insert_highlight(&db, s, "Seen and put off")
        .await
        .unwrap();
    db::snooze_highlight(&db, s, seen.id, Utc::now() - Duration::minutes(1))
        .await
        .unwrap();
    db::mark_highlight_seen(&db, s, seen.id).await.unwrap();
    let retracted = db::insert_highlight(&db, s, "Taken back and put off")
        .await
        .unwrap();
    db::snooze_highlight(&db, s, retracted.id, Utc::now() - Duration::minutes(1))
        .await
        .unwrap();
    db::retract_highlight(&db, s, retracted.id, "wrong")
        .await
        .unwrap();
    assert!(db::due_highlights(&db).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_can_take_back_a_highlight_the_user_has_snoozed(db: PgPool) {
    let s = session(&db, "dev").await;
    let put_off = db::insert_highlight(&db, s, "Merge pull request 12")
        .await
        .unwrap();
    db::snooze_highlight(&db, s, put_off.id, Utc::now() + Duration::hours(2))
        .await
        .unwrap();
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 0);

    // Snoozing isn't seeing it: the agent can still take it back, and it leaves the user's list for good.
    let retracted = match db::retract_highlight(&db, s, put_off.id, "It was pull request 21")
        .await
        .unwrap()
    {
        db::Retraction::Retracted(row) => row,
        _ => panic!("a snoozed highlight counts as not seen"),
    };
    assert!(retracted.retracted_at.is_some());
    assert_eq!(db::open_highlights(&db, s).await.unwrap(), 0);
    assert!(db::due_highlights(&db).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn sessions_that_could_make_room_are_the_quiet_idle_ones(db: PgPool) {
    let make = |kind: SessionKind, phase: Phase, minutes_ago: i64| {
        let db = db.clone();
        async move {
            let id = session_of_kind(&db, "dev", kind).await;
            db::set_phase(&db, id, phase).await.unwrap();
            sqlx::query(
                "update sessions set active_at = now() - make_interval(mins => $2) where id = $1",
            )
            .bind(id)
            .bind(minutes_ago as i32)
            .execute(&db)
            .await
            .unwrap();
            id
        }
    };
    let quiet = make(SessionKind::Work, Phase::Idle, 60).await;
    let kept = make(SessionKind::Review, Phase::Idle, 10).await;
    let reviewing = make(SessionKind::Review, Phase::Idle, 30).await;
    let author = session(&db, "dev").await;
    let proposal = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap();
    db::set_review_session(&db, proposal.id, reviewing)
        .await
        .unwrap();
    let recent = make(SessionKind::Work, Phase::Idle, 1).await;
    let working = make(SessionKind::Work, Phase::Working, 60).await;
    let parked = make(SessionKind::Work, Phase::Parked, 60).await;

    let found = db::room_candidates(&db, Utc::now() - Duration::minutes(5))
        .await
        .unwrap();
    let kept_of = |id: Uuid| {
        found
            .iter()
            .find(|(row, _)| row.id == id)
            .map(|(_, kept)| *kept)
    };
    // Longest quiet first, each with whether it's a reviewer with nothing to review.
    assert_eq!(found.first().map(|(row, _)| row.id), Some(quiet));
    assert_eq!(kept_of(quiet), Some(false));
    assert_eq!(kept_of(kept), Some(true));
    assert_eq!(kept_of(reviewing), Some(false));
    for other in [recent, working, parked] {
        assert_eq!(kept_of(other), None);
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn what_parked_and_stopped_sessions_keep_is_found_to_release(db: PgPool) {
    let parked = session(&db, "dev").await;
    db::set_phase(&db, parked, Phase::Parked).await.unwrap();
    let stopped = session(&db, "dev").await;
    db::set_phase(&db, stopped, Phase::Stopped).await.unwrap();
    let running = session(&db, "dev").await;
    db::set_phase(&db, running, Phase::Idle).await.unwrap();
    let deleted = session(&db, "dev").await;
    db::set_phase(&db, deleted, Phase::Parked).await.unwrap();
    db::mark_deleted(&db, deleted).await.unwrap();

    let ids = |rows: Vec<db::SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    let found = ids(db::unreleased(&db).await.unwrap());
    assert!(found.contains(&parked) && found.contains(&stopped));
    assert!(!found.contains(&running) && !found.contains(&deleted));

    // Released once; placed again, it has its objects back and is released again when it next parks.
    db::set_released(&db, parked, true).await.unwrap();
    assert!(!ids(db::unreleased(&db).await.unwrap()).contains(&parked));
    db::set_released(&db, parked, false).await.unwrap();
    assert!(ids(db::unreleased(&db).await.unwrap()).contains(&parked));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_stopped_sessions_volume_goes_after_a_week_unless_kept(db: PgPool) {
    let stopped = |days: i32, kept: bool| {
        let db = db.clone();
        async move {
            let id = session(&db, "dev").await;
            db::set_phase(&db, id, Phase::Stopped).await.unwrap();
            sqlx::query(
                "update sessions set stopped_at = now() - make_interval(days => $2) where id = $1",
            )
            .bind(id)
            .bind(days)
            .execute(&db)
            .await
            .unwrap();
            db::set_volume_kept(&db, id, kept).await.unwrap();
            id
        }
    };
    let old = stopped(8, false).await;
    let kept = stopped(8, true).await;
    let recent = stopped(2, false).await;
    let claimed: Vec<Uuid> = db::claim_stopped_purges(&db, Duration::days(7))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(claimed, [old]);
    assert!(
        db::get_session(&db, kept)
            .await
            .unwrap()
            .unwrap()
            .volume_kept
    );
    let _ = recent;

    // Once purged, its objects may go; a live session's may not, and an unknown one's are only reported.
    db::finish_purge(&db, old).await.unwrap();
    let unknown = Uuid::new_v4();
    let (known, purged) = db::known_sessions(&db, &[old, kept, recent, unknown])
        .await
        .unwrap();
    assert_eq!(purged, [old]);
    for id in [old, kept, recent] {
        assert!(known.contains(&id));
    }
    assert!(!known.contains(&unknown));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_disk_use_is_kept_while_it_is_parked(db: PgPool) {
    let id = session(&db, "dev").await;
    assert!(
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .disk
            .is_none()
    );
    db::set_disk(&db, id, 700_000_000, 20_000_000_000)
        .await
        .unwrap();
    db::set_phase(&db, id, Phase::Parked).await.unwrap();
    let disk = db::get_session(&db, id)
        .await
        .unwrap()
        .unwrap()
        .to_api()
        .disk
        .unwrap();
    assert_eq!((disk.used, disk.size), (700_000_000, 20_000_000_000));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_context_use_is_kept_and_says_when_it_changed(db: PgPool) {
    let id = session(&db, "dev").await;
    let context = |db: PgPool| async move {
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .context
    };
    let at = |secs: i64| chrono::DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap();
    assert!(context(db.clone()).await.is_none());
    assert!(
        db::set_context(&db, id, 41_000, 1_000_000, at(0))
            .await
            .unwrap()
    );
    assert!(
        !db::set_context(&db, id, 41_000, 1_000_000, at(1))
            .await
            .unwrap()
    );
    assert!(
        db::set_context(&db, id, 412_000, 1_000_000, at(2))
            .await
            .unwrap()
    );
    let kept = context(db.clone()).await.unwrap();
    assert_eq!((kept.used, kept.size), (412_000, 1_000_000));

    // After compaction it's lower, and a report that came in before that but is kept after it doesn't undo it.
    assert!(
        db::set_context(&db, id, 30_000, 1_000_000, at(4))
            .await
            .unwrap()
    );
    assert!(
        !db::set_context(&db, id, 420_000, 1_000_000, at(3))
            .await
            .unwrap()
    );
    let kept = context(db.clone()).await.unwrap();
    assert_eq!((kept.used, kept.size), (30_000, 1_000_000));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_users_read_position_only_moves_forward(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    assert_eq!(db::read_seq(&db, s, "dev").await.unwrap(), None);

    assert_eq!(db::set_read_seq(&db, s, "dev", 40).await.unwrap(), 40);
    // A late report from another UI of theirs doesn't take it back.
    assert_eq!(db::set_read_seq(&db, s, "dev", 25).await.unwrap(), 40);
    assert_eq!(db::set_read_seq(&db, s, "dev", 41).await.unwrap(), 41);
    assert_eq!(db::read_seq(&db, s, "dev").await.unwrap(), Some(41));
    // Per session, and per user.
    assert_eq!(db::read_seq(&db, other, "dev").await.unwrap(), None);
    assert_eq!(db::read_seq(&db, s, "someone-else").await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_claimed_volume_removal_cant_be_kept_and_is_retried_at_once(db: PgPool) {
    let id = session(&db, "dev").await;
    db::set_phase(&db, id, Phase::Stopped).await.unwrap();
    sqlx::query("update sessions set stopped_at = now() - interval '8 days' where id = $1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let stopped_at = |db: PgPool| async move {
        sqlx::query_scalar::<_, DateTime<Utc>>("select stopped_at from sessions where id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let first = stopped_at(db.clone()).await;
    let claimed = db::claim_stopped_purges(&db, Duration::days(7))
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);

    // Claimed: keeping it now would be a promise the removal under way breaks.
    assert!(!db::set_volume_kept(&db, id, true).await.unwrap());
    assert!(!db::get_session(&db, id).await.unwrap().unwrap().volume_kept);

    // The removal failed after stopping it again: it keeps when it first stopped, and is claimed again at once.
    db::set_phase(&db, id, Phase::Stopped).await.unwrap();
    assert_eq!(stopped_at(db.clone()).await, first);
    sqlx::query("update sessions set stopped_at = now() where id = $1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        db::claim_stopped_purges(&db, Duration::days(7))
            .await
            .unwrap()
            .len(),
        1
    );

    // Removed: its disk use is forgotten in the same update that records it, so it no longer counts in Settings' storage.
    db::set_disk(&db, id, 1, 2).await.unwrap();
    db::finish_volume_removal(&db, id).await.unwrap();
    assert!(
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .disk
            .is_none()
    );
    assert!(!db::set_volume_kept(&db, id, true).await.unwrap());
    assert!(
        db::claim_stopped_purges(&db, Duration::days(7))
            .await
            .unwrap()
            .is_empty()
    );

    // With its volume gone, it's still a session like any other: deleted, it can be restored.
    db::mark_deleted(&db, id).await.unwrap();
    assert!(
        db::deleted_sessions(&db, "dev")
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == id)
    );
    assert!(db::restore(&db, id).await.unwrap());
    assert!(
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .deleted_at
            .is_none()
    );

    // Before any claim, keeping it holds it back from the next one.
    let kept = session(&db, "dev").await;
    db::set_phase(&db, kept, Phase::Stopped).await.unwrap();
    sqlx::query("update sessions set stopped_at = now() - interval '8 days' where id = $1")
        .bind(kept)
        .execute(&db)
        .await
        .unwrap();
    assert!(db::set_volume_kept(&db, kept, true).await.unwrap());
    assert!(
        db::claim_stopped_purges(&db, Duration::days(7))
            .await
            .unwrap()
            .iter()
            .all(|row| row.id != kept)
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proposal_is_followed_only_while_undecided_and_a_withdrawal_waits_for_it(db: PgPool) {
    let s = session(&db, "dev").await;
    let pending = |db: PgPool| async move {
        db::insert_proposal(
            &db,
            s,
            "github.pr.create",
            ProposalStatus::Pending,
            &json!({"base": "old"}),
        )
        .await
        .unwrap()
        .id
    };
    let follow_to = |base: &'static str, ran: Arc<AtomicBool>| {
        move |_row: db::ProposalRow| async move {
            ran.store(true, Ordering::SeqCst);
            Ok(Some((ProposalStatus::Pending, json!({"base": base}), ())))
        }
    };

    // Withdrawn before the follow: its work, which would write to GitHub, doesn't run, and nothing changes.
    let withdrawn = pending(db.clone()).await;
    db::withdraw_proposal(&db, withdrawn, s, None)
        .await
        .unwrap()
        .unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    let followed = db::follow_while_undecided(&db, withdrawn, follow_to("main", ran.clone()))
        .await
        .unwrap();
    assert!(followed.is_none());
    assert!(!ran.load(Ordering::SeqCst));
    let kept = db::get_proposal(&db, withdrawn).await.unwrap().unwrap();
    assert_eq!(
        (kept.status, kept.payload),
        (ProposalStatus::Withdrawn, json!({"base": "old"}))
    );

    // Undecided, it's followed.
    let id = pending(db.clone()).await;
    let ran = Arc::new(AtomicBool::new(false));
    let (row, was, ()) = db::follow_while_undecided(&db, id, follow_to("main", ran.clone()))
        .await
        .unwrap()
        .unwrap();
    assert!(ran.load(Ordering::SeqCst));
    assert_eq!(
        (was, row.status, row.payload),
        (
            ProposalStatus::Pending,
            ProposalStatus::Pending,
            json!({"base": "main"})
        )
    );

    // A withdrawal that comes while it's being followed waits until that's done, then goes through.
    let (started, mut start) = tokio::sync::mpsc::channel::<()>(1);
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let following = tokio::spawn({
        let db = db.clone();
        async move {
            db::follow_while_undecided(&db, id, move |_row| async move {
                started.send(()).await.unwrap();
                finished.await.unwrap();
                Ok(Some((
                    ProposalStatus::Pending,
                    json!({"base": "trunk"}),
                    (),
                )))
            })
            .await
        }
    });
    start.recv().await.unwrap();
    let withdrawing = tokio::spawn({
        let db = db.clone();
        async move { db::withdraw_proposal(&db, id, s, Some("not needed")).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !withdrawing.is_finished(),
        "the withdrawal waits for the follow"
    );
    finish.send(()).unwrap();
    following.await.unwrap().unwrap().unwrap();
    let withdrawn = withdrawing.await.unwrap().unwrap().unwrap();
    assert_eq!(
        (withdrawn.status, withdrawn.payload),
        (ProposalStatus::Withdrawn, json!({"base": "trunk"}))
    );

    // Work that finds nothing moved changes nothing, and lets go of the proposal.
    let other = pending(db.clone()).await;
    let nothing = db::follow_while_undecided(&db, other, |_row| async {
        Ok(None::<(ProposalStatus, Value, ())>)
    })
    .await
    .unwrap();
    assert!(nothing.is_none());
    assert!(
        db::withdraw_proposal(&db, other, s, None)
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_conflicting_proposal_is_withdrawn_by_sloppod_unless_decided_first(db: PgPool) {
    let s = session(&db, "dev").await;
    let proposal = |status: ProposalStatus| {
        let db = db.clone();
        async move {
            db::insert_proposal(&db, s, "github.pr.create", status, &json!({"base": "main"}))
                .await
                .unwrap()
                .id
        }
    };
    let conflicting = |ran: Arc<AtomicBool>| {
        move |_row: db::ProposalRow| async move {
            ran.store(true, Ordering::SeqCst);
            Ok(Some("`sloppod/a` conflicts with `main` in `f`".to_owned()))
        }
    };

    // Undecided, in review or not: withdrawn, with the conflict as the reason.
    for status in [
        ProposalStatus::Pending,
        ProposalStatus::InReview,
        ProposalStatus::ChangesRequested,
    ] {
        let id = proposal(status).await;
        let ran = Arc::new(AtomicBool::new(false));
        let row = db::withdraw_while_undecided(&db, id, conflicting(ran))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (row.status, row.reason.as_deref(), row.decided_by.as_deref()),
            (
                ProposalStatus::Withdrawn,
                Some("`sloppod/a` conflicts with `main` in `f`"),
                Some("sloppod")
            ),
            "{status:?}"
        );
    }

    // One that merges cleanly is left alone.
    let clean = proposal(ProposalStatus::Pending).await;
    let left = db::withdraw_while_undecided(&db, clean, |_row| async { Ok(None) })
        .await
        .unwrap();
    assert!(left.is_none());
    let row = db::get_proposal(&db, clean).await.unwrap().unwrap();
    assert_eq!(row.status, ProposalStatus::Pending);

    // Decided first: the decision stands, and the check doesn't run.
    db::decide_proposal(
        &db,
        clean,
        ProposalStatus::Approved,
        &row.payload,
        None,
        "dev",
    )
    .await
    .unwrap()
    .unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    assert!(
        db::withdraw_while_undecided(&db, clean, conflicting(ran.clone()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(
        db::get_proposal(&db, clean).await.unwrap().unwrap().status,
        ProposalStatus::Approved
    );

    // A decision that comes while the check runs waits for it, and finds nothing left to decide if it conflicts.
    let id = proposal(ProposalStatus::Pending).await;
    let (started, mut start) = tokio::sync::mpsc::channel::<()>(1);
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let checking = tokio::spawn({
        let db = db.clone();
        async move {
            db::withdraw_while_undecided(&db, id, move |_row| async move {
                started.send(()).await.unwrap();
                finished.await.unwrap();
                Ok(Some("`sloppod/a` conflicts with `main`".to_owned()))
            })
            .await
        }
    });
    start.recv().await.unwrap();
    let deciding = tokio::spawn({
        let db = db.clone();
        async move {
            db::decide_proposal(
                &db,
                id,
                ProposalStatus::Approved,
                &json!({"base": "main"}),
                None,
                "dev",
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!deciding.is_finished(), "the decision waits for the check");
    finish.send(()).unwrap();
    checking.await.unwrap().unwrap().unwrap();
    assert!(deciding.await.unwrap().unwrap().is_none());
    assert_eq!(
        db::get_proposal(&db, id).await.unwrap().unwrap().status,
        ProposalStatus::Withdrawn
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proposal_with_changes_requested_is_followed_for_its_next_round_only_while_it_has_them(
    db: PgPool,
) {
    let s = session(&db, "dev").await;
    let asked = |db: PgPool| async move {
        db::insert_proposal(
            &db,
            s,
            "github.pr.create",
            ProposalStatus::ChangesRequested,
            &json!({"base": "old"}),
        )
        .await
        .unwrap()
        .id
    };
    // As request_review does: the next round, under the lock, only if changes are still requested.
    let next_round = |ran: Arc<AtomicBool>| {
        move |row: db::ProposalRow| async move {
            if row.status != ProposalStatus::ChangesRequested {
                return Ok(None);
            }
            ran.store(true, Ordering::SeqCst);
            Ok(Some((
                ProposalStatus::InReview,
                json!({"base": "main"}),
                (),
            )))
        }
    };
    // Withdrawn before the author asked for the next round: not followed, not sent to review.
    let withdrawn = asked(db.clone()).await;
    db::withdraw_proposal(&db, withdrawn, s, None)
        .await
        .unwrap()
        .unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    assert!(
        db::follow_while_undecided(&db, withdrawn, next_round(ran.clone()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(
        db::get_proposal(&db, withdrawn)
            .await
            .unwrap()
            .unwrap()
            .payload,
        json!({"base": "old"})
    );

    let id = asked(db.clone()).await;
    let ran = Arc::new(AtomicBool::new(false));
    let (row, was, ()) = db::follow_while_undecided(&db, id, next_round(ran.clone()))
        .await
        .unwrap()
        .unwrap();
    assert!(ran.load(Ordering::SeqCst));
    assert_eq!(
        (was, row.status, row.payload),
        (
            ProposalStatus::ChangesRequested,
            ProposalStatus::InReview,
            json!({"base": "main"})
        )
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_picked_model_waits_until_the_session_moves_onto_it(db: PgPool) {
    let id = session(&db, "dev").await;
    let pending = |db: PgPool| async move {
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .pending_model
    };
    db::set_pending_model(&db, id, Some("endpoint:x:qwen3-coder"))
        .await
        .unwrap();
    assert_eq!(
        pending(db.clone()).await.as_deref(),
        Some("endpoint:x:qwen3-coder")
    );
    // Moving the session takes the pick with it.
    db::set_model_and_endpoint(&db, id, "endpoint:x:qwen3-coder", None)
        .await
        .unwrap();
    assert_eq!(pending(db.clone()).await, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_models_offered_come_from_a_session_on_the_agent_s_own(db: PgPool) {
    let own = session(&db, "dev").await;
    let on_endpoint = session(&db, "dev").await;
    db::set_agent_session(&db, own, "a", &json!({"configOptions": "own"}))
        .await
        .unwrap();
    db::set_agent_session(&db, on_endpoint, "b", &json!({"configOptions": "aliases"}))
        .await
        .unwrap();
    db::set_model_and_endpoint(&db, on_endpoint, "endpoint:x:qwen3-coder", None)
        .await
        .unwrap();
    // The endpoint's session is the latest, but its agent's aliases aren't a choice.
    assert_eq!(
        db::latest_agent_state(&db, "dev", None).await.unwrap(),
        Some(json!({"configOptions": "own"}))
    );
    // Another agent's, newer still, isn't Claude Code's.
    let codex = session(&db, "dev").await;
    sqlx::query("update sessions set agent = 'codex' where id = $1")
        .bind(codex)
        .execute(&db)
        .await
        .unwrap();
    db::set_agent_session(&db, codex, "c", &json!({"configOptions": "codex"}))
        .await
        .unwrap();
    assert_eq!(
        db::latest_agent_state(&db, "dev", Some("claude-code"))
            .await
            .unwrap(),
        Some(json!({"configOptions": "own"}))
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_link_stays_open_until_it_expires(db: PgPool) {
    let s = session(&db, "dev").await;
    let other = session(&db, "dev").await;
    let link = |host: &str, target: &str| (host.to_owned(), target.to_owned());
    db::add_links(
        &db,
        s,
        &[link("example.com", "/a"), link("docs.example", "/b")],
        Utc::now() + Duration::hours(1),
    )
    .await
    .unwrap();
    db::add_links(
        &db,
        s,
        &[link("old.example", "/c")],
        Utc::now() - Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(
        db::linked_hosts(&db, s).await.unwrap(),
        ["docs.example", "example.com"]
    );
    assert_eq!(db::live_links(&db, s, "example.com").await.unwrap(), ["/a"]);
    assert!(
        db::live_links(&db, s, "old.example")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db::linked_hosts(&db, other).await.unwrap().is_empty());

    // Sent again, an expired link opens again; an earlier expiry never shortens a later one.
    db::add_links(
        &db,
        s,
        &[link("old.example", "/c")],
        Utc::now() + Duration::hours(1),
    )
    .await
    .unwrap();
    db::add_links(
        &db,
        s,
        &[link("example.com", "/a")],
        Utc::now() - Duration::hours(1),
    )
    .await
    .unwrap();
    assert_eq!(
        db::linked_hosts(&db, s).await.unwrap(),
        ["docs.example", "example.com", "old.example"]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_woken_for_news_settles_once_quiet_with_nothing_for_the_user(db: PgPool) {
    let settled = |db: PgPool| async move {
        db::settled_after_news(&db, Utc::now() + Duration::minutes(1))
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    assert!(settled(db.clone()).await.is_empty(), "not woken for news");

    db::set_woken_for_news(&db, s, true).await.unwrap();
    assert_eq!(settled(db.clone()).await, [s]);
    assert!(
        db::settled_after_news(&db, Utc::now() - Duration::minutes(1))
            .await
            .unwrap()
            .is_empty(),
        "not quiet for long enough"
    );

    // Something waiting on the user keeps it up.
    let highlight = db::insert_highlight(&db, s, "It's done").await.unwrap();
    assert!(settled(db.clone()).await.is_empty());
    db::mark_highlight_seen(&db, s, highlight.id).await.unwrap();
    let proposal = db::insert_proposal(
        &db,
        s,
        "github.issue.create",
        ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap();
    assert!(settled(db.clone()).await.is_empty());
    sqlx::query("update proposals set status = 'rejected' where id = $1")
        .bind(proposal.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(settled(db.clone()).await, [s]);

    // The user writing to it makes it theirs again.
    db::set_woken_for_news(&db, s, false).await.unwrap();
    assert!(settled(db.clone()).await.is_empty());

    // Only work sessions, and only idle ones.
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    db::set_phase(&db, reviewer, Phase::Idle).await.unwrap();
    db::set_woken_for_news(&db, reviewer, true).await.unwrap();
    db::set_woken_for_news(&db, s, true).await.unwrap();
    db::set_phase(&db, s, Phase::Working).await.unwrap();
    assert!(settled(db.clone()).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_idle_work_session_is_due_for_parking_once_quiet_with_no_question_open(db: PgPool) {
    let idle = |db: PgPool, quiet_since| async move {
        db::idle_since(&db, quiet_since)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    let later = Utc::now() + Duration::minutes(1);
    let s = session(&db, "dev").await;
    assert!(idle(db.clone(), later).await.is_empty(), "still starting");
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    assert_eq!(idle(db.clone(), later).await, [s]);
    assert!(
        idle(db.clone(), Utc::now() - Duration::minutes(1))
            .await
            .is_empty(),
        "not quiet for long enough"
    );

    // Pinned ones park too.
    db::set_pinned(&db, s, true).await.unwrap();
    assert_eq!(idle(db.clone(), later).await, [s]);

    // A question open for the user keeps it up; its answer would otherwise have to wake it.
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert!(idle(db.clone(), later).await.is_empty());
    db::forget_question(&db, question).await.unwrap();
    assert_eq!(idle(db.clone(), later).await, [s]);

    // Only work sessions that aren't deleted.
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    db::set_phase(&db, reviewer, Phase::Idle).await.unwrap();
    sqlx::query("update sessions set deleted_at = now() where id = $1")
        .bind(s)
        .execute(&db)
        .await
        .unwrap();
    assert!(idle(db.clone(), later).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_title_the_user_chooses_holds_against_the_agent(db: PgPool) {
    let s = session(&db, "dev").await;
    assert!(db::set_agent_title(&db, s, "Agent's").await.unwrap());
    db::set_custom_title(&db, s, "Mine").await.unwrap();
    assert!(!db::set_agent_title(&db, s, "Agent's again").await.unwrap());
    assert!(!db::set_auto_title(&db, s, "Adapter's").await.unwrap());
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.title, "Mine");
    assert!(row.custom_title);
}

#[sqlx::test]
async fn the_agents_name_outranks_its_adapters_title_and_a_chosen_one_outranks_both(db: PgPool) {
    let title = |id| {
        let db = db.clone();
        async move { db::get_session(&db, id).await.unwrap().unwrap().title }
    };

    let s = session(&db, "dev").await;
    assert!(db::set_auto_title(&db, s, "Adapter's").await.unwrap());
    assert!(db::set_agent_title(&db, s, "Agent's").await.unwrap());
    assert!(!db::set_auto_title(&db, s, "Adapter's again").await.unwrap());
    assert_eq!(title(s).await, "Agent's");
    // The agent can rename it when the work turns into something else.
    assert!(db::set_agent_title(&db, s, "Agent's second").await.unwrap());
    assert_eq!(title(s).await, "Agent's second");

    let chosen = Uuid::now_v7();
    db::insert_session(
        &db,
        NewSessionRow {
            id: chosen,
            owner: "dev",
            title: "The user's",
            custom_title: true,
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
    assert!(!db::set_agent_title(&db, chosen, "Agent's").await.unwrap());
    assert!(!db::set_auto_title(&db, chosen, "Adapter's").await.unwrap());
    let row = db::get_session(&db, chosen).await.unwrap().unwrap();
    assert_eq!(row.title, "The user's");
    assert!(row.custom_title);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_work_session_settles_once_its_pull_requests_have_landed_and_it_is_quiet(db: PgPool) {
    let settled = |db: PgPool| async move {
        db::settled_after_pulls(
            &db,
            Utc::now() + Duration::minutes(1),
            Utc::now() + Duration::minutes(1),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect::<Vec<_>>()
    };
    let opened = |db: PgPool, session: Uuid, number: i64| async move {
        let proposal = db::insert_proposal(
            &db,
            session,
            "github.pr.create",
            ProposalStatus::Pending,
            &json!({"repo": "O/R"}),
        )
        .await
        .unwrap();
        sqlx::query("update proposals set status = 'executed', result = $2 where id = $1")
            .bind(proposal.id)
            .bind(json!({"number": number}))
            .execute(&db)
            .await
            .unwrap();
    };
    let seen = |db: PgPool, session: Uuid, number: i64, state: &'static str| async move {
        db::save_pull_watch(&db, "o/r", number, session, &json!({"state": state}))
            .await
            .unwrap();
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    assert!(
        settled(db.clone()).await.is_empty(),
        "it opened no pull request"
    );

    opened(db.clone(), s, 1).await;
    assert!(settled(db.clone()).await.is_empty(), "not seen yet");
    seen(db.clone(), s, 1, "OPEN").await;
    assert!(settled(db.clone()).await.is_empty(), "still open");
    seen(db.clone(), s, 1, "MERGED").await;
    assert_eq!(settled(db.clone()).await, [s]);
    assert!(
        db::settled_after_pulls(
            &db,
            Utc::now() - Duration::minutes(1),
            Utc::now() + Duration::minutes(1)
        )
        .await
        .unwrap()
        .is_empty(),
        "not quiet for long enough"
    );

    // Every one of them has to have landed; closed counts.
    opened(db.clone(), s, 2).await;
    seen(db.clone(), s, 2, "OPEN").await;
    assert!(settled(db.clone()).await.is_empty());
    seen(db.clone(), s, 2, "CLOSED").await;
    assert_eq!(settled(db.clone()).await, [s]);

    // A proposal on its way, or anything waiting on the user, keeps it up.
    let next = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"repo": "o/r"}),
    )
    .await
    .unwrap();
    assert!(settled(db.clone()).await.is_empty(), "a proposal in review");
    for status in ["changes_requested", "pending", "approved"] {
        sqlx::query("update proposals set status = $2 where id = $1")
            .bind(next.id)
            .bind(status)
            .execute(&db)
            .await
            .unwrap();
        assert!(settled(db.clone()).await.is_empty(), "a proposal {status}");
    }
    sqlx::query("update proposals set status = 'withdrawn' where id = $1")
        .bind(next.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(settled(db.clone()).await, [s]);
    let highlight = db::insert_highlight(&db, s, "Merged").await.unwrap();
    assert!(settled(db.clone()).await.is_empty(), "an open highlight");
    db::mark_highlight_seen(&db, s, highlight.id).await.unwrap();
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert!(settled(db.clone()).await.is_empty(), "an open question");
    db::forget_question(&db, question).await.unwrap();
    assert_eq!(settled(db.clone()).await, [s]);

    // Only idle ones.
    db::set_phase(&db, s, Phase::Working).await.unwrap();
    assert!(settled(db.clone()).await.is_empty());
    db::set_phase(&db, s, Phase::Idle).await.unwrap();

    // Sub-sessions keep their own rule (#284).
    let child = session(&db, "dev").await;
    db::set_parent(&db, child, s).await.unwrap();
    db::set_phase(&db, child, Phase::Idle).await.unwrap();
    opened(db.clone(), child, 3).await;
    seen(db.clone(), child, 3, "MERGED").await;
    assert_eq!(settled(db.clone()).await, [s]);

    // Settling holds while it's parked; any other phase clears it, and a park that didn't happen takes it back.
    let settled_at =
        |db: PgPool| async move { db::get_session(&db, s).await.unwrap().unwrap().settled_at };
    db::set_settled(&db, s, true).await.unwrap();
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    assert!(settled_at(db.clone()).await.is_some());
    db::set_settled(&db, s, false).await.unwrap();
    assert!(
        settled_at(db.clone()).await.is_some(),
        "parked, so it stays"
    );
    db::set_phase(&db, s, Phase::Starting).await.unwrap();
    assert!(settled_at(db.clone()).await.is_none(), "woken");
    db::set_settled(&db, s, true).await.unwrap();
    db::set_settled(&db, s, false).await.unwrap();
    assert!(
        settled_at(db.clone()).await.is_none(),
        "the park didn't happen"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_work_session_that_declared_itself_done_settles_under_the_same_guards(db: PgPool) {
    let settled = |db: PgPool| async move {
        db::settled_after_pulls(
            &db,
            Utc::now() + Duration::minutes(1),
            Utc::now() + Duration::minutes(1),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect::<Vec<_>>()
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    assert!(settled(db.clone()).await.is_empty(), "not declared done");

    db::set_finished(&db, s, Some("Answered the question"))
        .await
        .unwrap();
    assert_eq!(settled(db.clone()).await, [s]);
    // Quiet by its own threshold, not that of sessions whose pull requests landed.
    let quiet_for = |db: PgPool, landed: i64, finished: i64| async move {
        db::settled_after_pulls(
            &db,
            Utc::now() + Duration::minutes(landed),
            Utc::now() + Duration::minutes(finished),
        )
        .await
        .unwrap()
        .len()
    };
    assert_eq!(quiet_for(db.clone(), -1, 1).await, 1);
    assert_eq!(
        quiet_for(db.clone(), 1, -1).await,
        0,
        "not quiet for long enough"
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    let finished = row.to_api().finished.unwrap();
    assert_eq!(finished.summary, "Answered the question");

    // Its pull requests still have to land, and nothing may wait on the user.
    let proposal = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({"repo": "O/R"}),
    )
    .await
    .unwrap();
    assert!(settled(db.clone()).await.is_empty(), "a proposal pending");
    sqlx::query(
        "update proposals set status = 'executed', result = '{\"number\": 1}' where id = $1",
    )
    .bind(proposal.id)
    .execute(&db)
    .await
    .unwrap();
    db::save_pull_watch(&db, "o/r", 1, s, &json!({"state": "OPEN"}))
        .await
        .unwrap();
    assert!(
        settled(db.clone()).await.is_empty(),
        "its pull request open"
    );
    db::save_pull_watch(&db, "o/r", 1, s, &json!({"state": "MERGED"}))
        .await
        .unwrap();
    assert_eq!(settled(db.clone()).await, [s]);
    let highlight = db::insert_highlight(&db, s, "Look").await.unwrap();
    assert!(settled(db.clone()).await.is_empty(), "an open highlight");
    db::mark_highlight_seen(&db, s, highlight.id).await.unwrap();

    // A sub-session reports instead.
    let child = session(&db, "dev").await;
    db::set_parent(&db, child, s).await.unwrap();
    db::set_phase(&db, child, Phase::Idle).await.unwrap();
    db::set_finished(&db, child, Some("Done")).await.unwrap();
    assert_eq!(settled(db.clone()).await, [s]);

    // Taken back, it waits to be declared again.
    db::set_finished(&db, s, None).await.unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert!(row.finished_at.is_none() && row.finish_summary.is_none());
    // The pull request it opened has landed, so it settles for that still.
    assert_eq!(settled(db.clone()).await, [s]);
}

#[sqlx::test]
async fn a_first_message_with_images_is_its_text_then_its_images(db: PgPool) {
    let id = session(&db, "alice").await;
    // An image alone: the empty text isn't a block.
    let image = json!({"type": "image", "mimeType": "image/png", "data": "iVBORw0K", "uri": "https://example.com/a.png"});
    db::set_pending_images(&db, id, std::slice::from_ref(&image))
        .await
        .unwrap();
    assert_eq!(
        db::pending_prompt(&db, id).await.unwrap(),
        Some(vec![image.clone()])
    );
    sqlx::query("update sessions set pending_prompt = 'What is this?' where id = $1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        db::pending_prompt(&db, id).await.unwrap(),
        Some(vec![
            json!({"type": "text", "text": "What is this?"}),
            image
        ])
    );
    db::clear_pending_prompt(&db, id).await.unwrap();
    assert_eq!(db::pending_prompt(&db, id).await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_checkouts_are_kept_and_each_state_is_nudged_once(db: PgPool) {
    use sloppod_protocol::link::Checkout;
    let checkout = |uncommitted, unpushed| Checkout {
        path: "repo".to_owned(),
        head: Some("abc".to_owned()),
        uncommitted,
        unpushed,
    };
    let s = session(&db, "dev").await;
    let unpushed = |db: PgPool| async move {
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .unpushed_work()
    };
    assert_eq!(unpushed(db.clone()).await, None, "not reported yet");
    let at = |minutes| Utc::now() - Duration::minutes(10) + Duration::minutes(minutes);
    assert!(
        db::set_checkouts(&db, s, &[checkout(false, 0)], true, false, at(0))
            .await
            .unwrap()
    );
    assert_eq!(unpushed(db.clone()).await, Some(Vec::new()));
    assert!(
        db::set_checkouts(&db, s, &[checkout(true, 2)], true, false, at(2))
            .await
            .unwrap()
    );
    assert_eq!(unpushed(db.clone()).await, Some(vec![checkout(true, 2)]));
    // A clean report taken before the dirty one, arriving after it, doesn't replace it.
    assert!(
        !db::set_checkouts(&db, s, &[checkout(false, 0)], true, false, at(1))
            .await
            .unwrap()
    );
    assert_eq!(unpushed(db.clone()).await, Some(vec![checkout(true, 2)]));
    // One that couldn't read every checkout and found nothing isn't taken as clean.
    assert!(
        db::set_checkouts(&db, s, &[], false, false, at(3))
            .await
            .unwrap()
    );
    assert_eq!(unpushed(db.clone()).await, None);
    assert!(
        db::set_checkouts(&db, s, &[checkout(true, 2)], false, false, at(4))
            .await
            .unwrap()
    );
    assert_eq!(unpushed(db.clone()).await, Some(vec![checkout(true, 2)]));
    // Only the report taken as the pod stops is the workspace as it's left, until the session is placed again.
    let row = |db: PgPool| async move { db::get_session(&db, s).await.unwrap().unwrap() };
    assert!(!row(db.clone()).await.checkouts_final);
    assert!(
        db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, at(5))
            .await
            .unwrap()
    );
    assert!(row(db.clone()).await.checkouts_final);
    db::unfinal_checkouts(&db, s).await.unwrap();
    assert!(!row(db.clone()).await.checkouts_final);
    // A final report taken before the pod ran again, arriving after, is kept but doesn't count as final.
    assert!(
        db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, at(6))
            .await
            .unwrap()
    );
    assert!(!row(db.clone()).await.checkouts_final);
    // One taken after does.
    assert!(
        db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, Utc::now())
            .await
            .unwrap()
    );
    assert!(row(db.clone()).await.checkouts_final);

    assert_eq!(
        db::claim_checkouts_nudge(&db, s, "a").await.unwrap(),
        Some(None)
    );
    assert_eq!(db::claim_checkouts_nudge(&db, s, "a").await.unwrap(), None);
    assert_eq!(
        db::claim_checkouts_nudge(&db, s, "b").await.unwrap(),
        Some(Some("a".to_owned()))
    );
    // A nudge that wasn't sent is taken back, so the same state can be raised again.
    db::unclaim_checkouts_nudge(&db, s, "b", Some("a"))
        .await
        .unwrap();
    assert_eq!(
        db::claim_checkouts_nudge(&db, s, "b").await.unwrap(),
        Some(Some("a".to_owned()))
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_long_parked_session_is_archived_only_when_its_work_is_known_to_be_pushed(db: PgPool) {
    use sloppod_protocol::link::Checkout;
    let due = |db: PgPool, quiet_since: Option<DateTime<Utc>>| async move {
        db::due_for_archive(&db, quiet_since)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    let later = Some(Utc::now() + Duration::minutes(1));
    let checkout = |uncommitted, unpushed| Checkout {
        path: "repo".to_owned(),
        head: Some("abc".to_owned()),
        uncommitted,
        unpushed,
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    assert!(due(db.clone(), later).await.is_empty(), "never reported");
    db::set_checkouts(&db, s, &[checkout(true, 0)], true, true, Utc::now())
        .await
        .unwrap();
    assert!(
        due(db.clone(), later).await.is_empty(),
        "changes not committed"
    );
    db::set_checkouts(&db, s, &[checkout(false, 1)], true, true, Utc::now())
        .await
        .unwrap();
    assert!(
        due(db.clone(), later).await.is_empty(),
        "a commit on no remote"
    );
    db::set_checkouts(&db, s, &[checkout(false, 0)], false, true, Utc::now())
        .await
        .unwrap();
    assert!(
        due(db.clone(), later).await.is_empty(),
        "a checkout that could not be read"
    );
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(due(db.clone(), later).await, [s]);
    // Placed again, it may have changed its workspace after its last report: one that stopped without a final report
    // (its pod killed, say) isn't archived on the strength of a clean one from before.
    db::unfinal_checkouts(&db, s).await.unwrap();
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, false, Utc::now())
        .await
        .unwrap();
    assert!(
        due(db.clone(), later).await.is_empty(),
        "no report from as its pod stopped"
    );
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(due(db.clone(), later).await, [s]);
    assert!(
        due(db.clone(), Some(Utc::now() - Duration::minutes(1)))
            .await
            .is_empty(),
        "not quiet for long enough"
    );
    assert!(due(db.clone(), None).await.is_empty(), "turned off");

    db::set_pinned(&db, s, true).await.unwrap();
    assert!(due(db.clone(), later).await.is_empty(), "pinned");
    // The owner's asking archives it all the same, even with archiving turned off.
    db::set_checkouts(&db, s, &[checkout(true, 3)], true, true, Utc::now())
        .await
        .unwrap();
    db::request_archive(&db, s).await.unwrap();
    assert_eq!(due(db.clone(), None).await, [s]);

    db::set_archived(&db, s).await.unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert!(row.archived_at.is_some() && row.archive_requested_at.is_none());
    assert_eq!(row.unpushed_work(), None, "its checkouts went with it");
    assert!(due(db.clone(), None).await.is_empty(), "archived already");

    db::set_unarchived(&db, s).await.unwrap();
    assert!(
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .archived_at
            .is_none()
    );

    // Only parked ones.
    let idle = session(&db, "dev").await;
    db::set_phase(&db, idle, Phase::Idle).await.unwrap();
    db::set_checkouts(&db, idle, &[], true, true, Utc::now())
        .await
        .unwrap();
    db::request_archive(&db, idle).await.unwrap();
    assert!(due(db.clone(), later).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_long_parked_session_without_a_final_report_is_checked_once(db: PgPool) {
    use sloppod_protocol::link::Checkout;
    let ids = |rows: Vec<db::SessionRow>| rows.into_iter().map(|s| s.id).collect::<Vec<_>>();
    let to_check = |db: PgPool, quiet_since: DateTime<Utc>| async move {
        ids(db::due_for_archive_check(&db, quiet_since).await.unwrap())
    };
    let due = |db: PgPool, quiet_since: DateTime<Utc>| async move {
        ids(db::due_for_archive(&db, Some(quiet_since)).await.unwrap())
    };
    let clean = || Checkout {
        path: "repo".to_owned(),
        head: Some("abc".to_owned()),
        uncommitted: false,
        unpushed: 0,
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

    let kind = crate::proposals::GrantRequest::new(db.clone());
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

    // Held already, it's refused when asked for, and when a second request is approved.
    let held = refused(
        ask(json!({"capability": "packages", "reason": "r"}))
            .await
            .unwrap_err(),
    );
    assert!(held.contains("already has packages"), "{held}");
    assert!(
        kind.execute(&context().await, Uuid::now_v7(), &payload)
            .await
            .is_err()
    );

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

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_servers_due_to_an_agent_are_kept_with_its_session(db: PgPool) {
    let s = session(&db, "dev").await;
    assert!(db::tools_due(&db, s).await.unwrap().is_empty());
    let due = vec!["victorialogs".to_owned(), "docs".to_owned()];
    db::set_tools_due(&db, s, &due).await.unwrap();
    assert_eq!(db::tools_due(&db, s).await.unwrap(), due);
    db::set_tools_due(&db, s, &[]).await.unwrap();
    assert!(db::tools_due(&db, s).await.unwrap().is_empty());
}
