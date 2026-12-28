//! Tests of the queries against a real Postgres; `mise run check` provides one through `DATABASE_URL`.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sloppod_protocol::api::{self, Phase, ProposalStatus, ReviewPolicy, SessionKind};
use sqlx::PgPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

use crate::db::{self, NewSessionRow};
use crate::test_util::*;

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

    let resumed: Vec<Uuid> = crate::executions::claimable(&db)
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
async fn a_tools_problem_outlasts_the_agent_being_ready_until_a_start_installs_them(db: PgPool) {
    let s = session(&db, "dev").await;
    let problem = "mise install failed: node@22 wasn't found";
    assert_eq!(
        db::set_tools_problem(&db, s, Some(problem)).await.unwrap(),
        None
    );
    db::clear_agent_status(&db, s).await.unwrap();
    let row = db::get_session(&db, s).await.unwrap().unwrap().to_api();
    assert_eq!(row.tools_problem.as_deref(), Some(problem));

    assert_eq!(
        db::set_tools_problem(&db, s, None)
            .await
            .unwrap()
            .as_deref(),
        Some(problem)
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap().to_api();
    assert_eq!(row.tools_problem, None);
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
        db::claim_purges(&db, chrono::Duration::days(7), None)
            .await
            .unwrap()
            .is_empty()
    );

    // Restored, it's back among the sessions and no purge claims it.
    assert!(db::restore(&db, deleted).await.unwrap());
    assert!(!db::restore(&db, deleted).await.unwrap());
    assert!(
        db::claim_purges(&db, chrono::Duration::zero(), None)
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
            db::claim_purges(&db, chrono::Duration::zero(), None)
                .await
                .unwrap()
        ),
        [s]
    );

    // Claimed, it can't be restored, and it's no longer offered for restoring.
    assert!(!db::restore(&db, s).await.unwrap());
    assert!(db::deleted_sessions(&db, "dev").await.unwrap().is_empty());

    sqlx::query("insert into credentials (id, owner, kind, name, secret) values (gen_random_uuid(), 'dev', 'claude', 'Work', '')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("insert into session_attached_accounts (session_id, kind, credential_id) select $1, 'claude', id from credentials")
        .bind(s.to_string())
        .execute(&db)
        .await
        .unwrap();
    // Cleanup failed, so the next sweep claims it again; once done, never again.
    assert_eq!(
        claimed(
            db::claim_purges(&db, chrono::Duration::zero(), None)
                .await
                .unwrap()
        ),
        [s]
    );
    db::finish_purge(&db, s).await.unwrap();
    let attached: i64 = sqlx::query_scalar("select count(*) from session_attached_accounts")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(attached, 0, "a purged session keeps no attached account");
    assert!(
        db::claim_purges(&db, chrono::Duration::zero(), None)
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
    db::end_stack_watch(&db, ids[0]).await.unwrap();
    assert!(
        db::merging_stacks(&db).await.unwrap().is_empty(),
        "not once its watch ended"
    );
}

/// A landing one worker recorded isn't set back by another that read the pull request as waiting before, and then
/// found it gone (auto-merge already on).
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_landing_recorded_is_not_set_back(db: PgPool) {
    let s = session(&db, "dev").await;
    let id = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    db::decide_proposal(&db, id, ProposalStatus::Approved, &json!({}), None, "dev")
        .await
        .unwrap()
        .unwrap();
    let waits = json!({"auto_merge_waits": true});
    db::finish_proposal(&db, id, ProposalStatus::Executed, Some(&waits), None)
        .await
        .unwrap();
    assert_eq!(db::pulls_waiting_to_merge(&db).await.unwrap().len(), 1);
    db::stop_waiting_to_merge(&db, id, true).await.unwrap();
    db::stop_waiting_to_merge(&db, id, false).await.unwrap();
    let result = db::get_proposal(&db, id)
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap();
    assert_eq!(result["auto_merge"], true);
    assert!(db::pulls_waiting_to_merge(&db).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_transcript_reads_a_chunk_at_a_time(db: PgPool) {
    let s = session(&db, "dev").await;
    crate::transcripts::replace(&db, s, "b.jsonl", b"0123456789")
        .await
        .unwrap();
    crate::transcripts::replace(&db, s, "a.jsonl", b"x")
        .await
        .unwrap();
    assert_eq!(
        crate::transcripts::lens(&db, s).await.unwrap(),
        [("a.jsonl".to_owned(), 1), ("b.jsonl".to_owned(), 10)]
    );
    assert_eq!(
        crate::transcripts::head(&db, s, "b.jsonl").await.unwrap(),
        Some((10, 0))
    );
    assert_eq!(
        crate::transcripts::head(&db, s, "c.jsonl").await.unwrap(),
        None
    );
    let mut read = Vec::new();
    let mut offset = 0;
    loop {
        let crate::transcripts::At::Tail(chunk) =
            crate::transcripts::at(&db, s, "b.jsonl", 0, offset, 4)
                .await
                .unwrap()
        else {
            panic!("all of it is in the tail");
        };
        if chunk.is_empty() {
            break;
        }
        offset += chunk.len() as i64;
        read.extend(chunk);
    }
    assert_eq!(read, b"0123456789");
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

/// An executed proposal of `kind` on pull request `number` of `repo`, with `fingerprint` in its result if any.
async fn executed_merge(
    db: &PgPool,
    s: uuid::Uuid,
    kind: &str,
    payload: Value,
    number: u64,
    fingerprint: Option<&str>,
) {
    let id = db::insert_proposal(db, s, kind, ProposalStatus::Pending, &payload)
        .await
        .unwrap()
        .id;
    db::decide_proposal(db, id, ProposalStatus::Approved, &payload, None, "dev")
        .await
        .unwrap()
        .unwrap();
    let mut result = json!({"number": number, "auto_merge": true});
    if let Some(fingerprint) = fingerprint {
        result["fingerprint"] = json!(fingerprint);
    }
    db::finish_proposal(db, id, ProposalStatus::Executed, Some(&result), None)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_pull_requests_fingerprint_is_found_by_repository_and_number(db: PgPool) {
    let s = session(&db, "dev").await;
    for (repo, number, fingerprint) in [("O/R", 7, Some("abc")), ("o/r", 8, None)] {
        let payload = json!({"repo": repo, "auto_merge": true, "head_sha": "h1"});
        executed_merge(&db, s, "github.pr.create", payload, number, fingerprint).await;
    }
    // Opened without auto-merge, it was never approved to merge itself.
    executed_merge(
        &db,
        s,
        "github.pr.create",
        json!({"repo": "o/r", "auto_merge": false}),
        9,
        Some("x"),
    )
    .await;
    assert_eq!(
        db::pull_fingerprint(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("abc")
    );
    assert_eq!(
        db::pull_approved_head(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("h1")
    );
    assert_eq!(db::pull_fingerprint(&db, "o/r", 8).await.unwrap(), None);
    assert_eq!(db::pull_fingerprint(&db, "o/r", 9).await.unwrap(), None);
    assert_eq!(db::pull_fingerprint(&db, "o/other", 7).await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_latest_approval_to_merge_is_the_one_in_effect_fingerprint_or_not(db: PgPool) {
    let s = session(&db, "dev").await;
    executed_merge(
        &db,
        s,
        "github.pr.create",
        json!({"repo": "o/r", "auto_merge": true, "head_sha": "h1"}),
        7,
        Some("abc"),
    )
    .await;
    executed_merge(
        &db,
        s,
        "github.pr.merge",
        json!({"repo": "o/r", "number": 7, "head_sha": "h2"}),
        7,
        Some("def"),
    )
    .await;
    assert_eq!(
        db::pull_fingerprint(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("def")
    );
    assert_eq!(
        db::pull_approved_head(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("h2")
    );
    // Approved again with a binary change: no fingerprint, so a push can't be taken for an older approved change.
    executed_merge(
        &db,
        s,
        "github.pr.merge",
        json!({"repo": "o/r", "number": 7, "head_sha": "h3"}),
        7,
        None,
    )
    .await;
    assert_eq!(db::pull_fingerprint(&db, "o/r", 7).await.unwrap(), None);
    assert_eq!(
        db::pull_approved_head(&db, "o/r", 7)
            .await
            .unwrap()
            .as_deref(),
        Some("h3")
    );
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
        db::set_repo_credential(
            &db,
            id,
            "dev/app",
            Some(&json!({"credential": "c1", "as": "dev"}))
        )
        .await
        .unwrap()
    );
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert_eq!(context.repo_credential("dev/app"), Some("c1"));
    assert_eq!(
        sloppod_base::capabilities::describe(&context.grants[0]),
        "Dev/App: read, and push the session branch `sloppod/x` and branches named after it, as dev (the user's own \
         GitHub token)."
    );
    assert_eq!(
        context.writable_repo_for("dev/app").and_then(|g| g.branch),
        Some("sloppod/x")
    );

    // Moved to another token, it says nothing of the one before, such as that it was a bot's.
    let bot = json!({"credential": "c2", "as": "helper", "account": "bot"});
    assert!(
        db::set_repo_credential(&db, id, "dev/app", Some(&bot))
            .await
            .unwrap()
    );
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert!(!context.repo_as_person("dev/app"));
    let person = json!({"credential": "c1", "as": "dev"});
    db::set_repo_credential(&db, id, "dev/app", Some(&person))
        .await
        .unwrap();
    let context = db::get_session(&db, id).await.unwrap().unwrap().context();
    assert!(context.repo_as_person("dev/app"));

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

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn web_read_runs_out_a_day_after_its_last_use(db: PgPool) {
    use sloppod_contracts::Grant;

    let id = session(&db, "dev").await;
    let grant = db::grant(&db, id, &Grant::new("web:read", json!({})), None)
        .await
        .unwrap();
    let api_grant = || async {
        db::get_session(&db, id)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .grants
            .into_iter()
            .find(|g| g.capability == "web:read")
            .unwrap()
    };
    let given = api_grant().await;
    assert_eq!(given.idle_for, Some(86400));
    let expires = |g: &sloppod_protocol::api::Grant| {
        chrono::DateTime::parse_from_rfc3339(g.expires_at.as_deref().unwrap()).unwrap()
    };
    assert!(
        (expires(&given).timestamp() - (Utc::now() + Duration::days(1)).timestamp()).abs() < 60
    );

    // A use moves it a day on from now.
    sqlx::query("update session_grants set expires_at = now() + interval '1 hour' where id = $1")
        .bind(grant)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(db::slide_grants(&db, id, "web:read").await.unwrap(), 1);
    assert!(expires(&api_grant().await) > Utc::now() + Duration::hours(23));

    // One set by hand is fixed, and doesn't move.
    let fixed = Utc::now() + Duration::hours(2);
    assert!(
        db::change_grant(&db, id, grant, None, Some(Some(fixed)))
            .await
            .unwrap()
    );
    assert_eq!(api_grant().await.idle_for, None);
    assert_eq!(db::slide_grants(&db, id, "web:read").await.unwrap(), 0);
    assert_eq!(expires(&api_grant().await).timestamp(), fixed.timestamp());

    // Others given without an expiry don't run out.
    db::grant(&db, id, &Grant::new("packages", json!({})), None)
        .await
        .unwrap();
    let packages = db::get_session(&db, id)
        .await
        .unwrap()
        .unwrap()
        .to_api()
        .grants
        .into_iter()
        .find(|g| g.capability == "packages")
        .unwrap();
    assert!(packages.expires_at.is_none() && packages.idle_for.is_none());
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
    let utility = make(SessionKind::Utility, Phase::Idle, 120).await;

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
    for other in [recent, working, parked, utility] {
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
    let found = ids(db::unreleased(&db, None).await.unwrap());
    assert!(found.contains(&parked) && found.contains(&stopped));
    assert!(!found.contains(&running) && !found.contains(&deleted));

    // Released once; placed again, it has its objects back and is released again when it next parks.
    db::set_released(&db, parked, true).await.unwrap();
    assert!(!ids(db::unreleased(&db, None).await.unwrap()).contains(&parked));
    db::set_released(&db, parked, false).await.unwrap();
    assert!(ids(db::unreleased(&db, None).await.unwrap()).contains(&parked));

    // One woken since a sweep read it as parked isn't recorded as released.
    db::set_phase(&db, parked, Phase::Starting).await.unwrap();
    db::set_released(&db, parked, true).await.unwrap();
    db::set_phase(&db, parked, Phase::Parked).await.unwrap();
    assert!(ids(db::unreleased(&db, None).await.unwrap()).contains(&parked));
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
    let claimed: Vec<Uuid> = db::claim_stopped_purges(&db, Duration::days(7), None)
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
async fn a_sessions_reply_seq_follows_its_agent_messages_only(db: PgPool) {
    let s = session(&db, "dev").await;
    let reply_seq = async || {
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .reply_seq
    };
    assert_eq!(reply_seq().await, None);

    let (said, _) = db::append_event(
        &db,
        s,
        &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}),
    )
    .await
    .unwrap();
    assert_eq!(reply_seq().await, Some(said));
    // A tool call, a notice or the user's own message isn't a reply to read.
    for update in [
        json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Read"}),
        json!({"sessionUpdate": "notice", "severity": "info", "title": "Parked"}),
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "Thanks"}}),
    ] {
        db::append_event(&db, s, &update).await.unwrap();
    }
    assert_eq!(reply_seq().await, Some(said));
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
    let claimed = db::claim_stopped_purges(&db, Duration::days(7), None)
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
        db::claim_stopped_purges(&db, Duration::days(7), None)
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
        db::claim_stopped_purges(&db, Duration::days(7), None)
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
        db::claim_stopped_purges(&db, Duration::days(7), None)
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

    // A question open for the user doesn't keep it up: its answer wakes it.
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert_eq!(idle(db.clone(), later).await, [s]);
    // A sub-session's does: its answer's wake can find its tree full.
    let parent = session(&db, "dev").await;
    db::set_parent(&db, s, parent).await.unwrap();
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
async fn an_idle_work_session_with_nothing_at_stake_is_due_for_parking_sooner(db: PgPool) {
    let clear = |db: PgPool, quiet_since| async move {
        db::idle_and_clear_since(&db, quiet_since)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    use sloppod_protocol::link::Checkout;
    let checkout = |uncommitted, unpushed| Checkout {
        path: "repo".into(),
        head: Some("abc".into()),
        uncommitted,
        unpushed,
        branches: Vec::new(),
        stashes: 0,
    };
    let later = Utc::now() + Duration::minutes(1);
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    assert!(
        clear(db.clone(), later).await.is_empty(),
        "no checkout report yet"
    );
    db::set_checkouts(&db, s, &[checkout(false, 0)], false, false, Utc::now())
        .await
        .unwrap();
    assert!(
        clear(db.clone(), later).await.is_empty(),
        "a report that couldn't read every checkout"
    );
    db::set_checkouts(&db, s, &[checkout(false, 1)], true, false, Utc::now())
        .await
        .unwrap();
    assert!(clear(db.clone(), later).await.is_empty(), "work unpushed");
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, false, Utc::now())
        .await
        .unwrap();
    assert_eq!(clear(db.clone(), later).await, [s]);
    assert!(
        clear(db.clone(), Utc::now() - Duration::minutes(1))
            .await
            .is_empty(),
        "not quiet for long enough"
    );

    // A pull request it opened that's still open keeps it up; one that landed doesn't.
    let proposal = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"repo": "O/R"}),
    )
    .await
    .unwrap();
    for status in ["in_review", "changes_requested", "pending", "approved"] {
        sqlx::query("update proposals set status = $2 where id = $1")
            .bind(proposal.id)
            .bind(status)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            clear(db.clone(), later).await.is_empty(),
            "a proposal {status}"
        );
    }
    sqlx::query("update proposals set status = 'executed', result = $2 where id = $1")
        .bind(proposal.id)
        .bind(json!({"number": 1}))
        .execute(&db)
        .await
        .unwrap();
    assert!(clear(db.clone(), later).await.is_empty(), "not seen yet");
    db::save_pull_watch(&db, "o/r", 1, s, &json!({"state": "OPEN"}))
        .await
        .unwrap();
    assert!(clear(db.clone(), later).await.is_empty(), "still open");
    db::save_pull_watch(&db, "o/r", 1, s, &json!({"state": "MERGED"}))
        .await
        .unwrap();
    assert_eq!(clear(db.clone(), later).await, [s]);

    // Anything waiting on the user keeps it up.
    let highlight = db::insert_highlight(&db, s, "Look").await.unwrap();
    assert!(
        clear(db.clone(), later).await.is_empty(),
        "an open highlight"
    );
    db::mark_highlight_seen(&db, s, highlight.id).await.unwrap();
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert!(
        clear(db.clone(), later).await.is_empty(),
        "an open question"
    );
    db::forget_question(&db, question).await.unwrap();
    assert_eq!(clear(db.clone(), later).await, [s]);

    // Not sub-sessions, nor other kinds, nor ones not idle.
    let child = session(&db, "dev").await;
    db::set_parent(&db, child, s).await.unwrap();
    db::set_phase(&db, child, Phase::Idle).await.unwrap();
    db::set_checkouts(&db, child, &[checkout(false, 0)], true, false, Utc::now())
        .await
        .unwrap();
    let reviewer = session_of_kind(&db, "dev", SessionKind::Review).await;
    db::set_phase(&db, reviewer, Phase::Idle).await.unwrap();
    db::set_checkouts(
        &db,
        reviewer,
        &[checkout(false, 0)],
        true,
        false,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(clear(db.clone(), later).await, [s]);
    db::set_phase(&db, s, Phase::Working).await.unwrap();
    assert!(clear(db.clone(), later).await.is_empty());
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
        branches: Vec::new(),
        stashes: 0,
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
        db::due_for_archive(&db, quiet_since, None)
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
        branches: Vec::new(),
        stashes: 0,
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
    let branched = Checkout {
        branches: vec!["side".to_owned()],
        ..checkout(false, 0)
    };
    db::set_checkouts(&db, s, &[branched], true, true, Utc::now())
        .await
        .unwrap();
    assert!(
        due(db.clone(), later).await.is_empty(),
        "a branch not checked out with commits on no remote"
    );
    let stashed = Checkout {
        stashes: 1,
        ..checkout(false, 0)
    };
    db::set_checkouts(&db, s, &[stashed], true, true, Utc::now())
        .await
        .unwrap();
    assert!(due(db.clone(), later).await.is_empty(), "a stash entry");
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
async fn a_parked_session_held_back_from_archiving_says_why(db: PgPool) {
    use db::{HoldReason, MissingReport};
    use sloppod_protocol::link::Checkout;
    let later = Utc::now() + Duration::minutes(1);
    let held = |db: PgPool| async move {
        db::held_from_archive(&db, later)
            .await
            .unwrap()
            .into_iter()
            .map(|h| (h.id, h.reasons()))
            .collect::<Vec<_>>()
    };
    let checkout = |path: &str, unpushed| Checkout {
        path: path.to_owned(),
        head: Some("abc".to_owned()),
        uncommitted: false,
        unpushed,
        branches: Vec::new(),
        stashes: 0,
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    // Not checked yet: the check decides it.
    assert_eq!(held(db.clone()).await, [(s, vec![])]);
    db::begin_archive_check(&db, s).await.unwrap();
    assert_eq!(
        held(db.clone()).await,
        [(
            s,
            vec![HoldReason::NoFinalReport(MissingReport::NeverReported)]
        )]
    );
    db::set_checkouts(&db, s, &[checkout("a", 0)], false, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(
        held(db.clone()).await,
        [(
            s,
            vec![HoldReason::NoFinalReport(MissingReport::Incomplete)]
        )]
    );
    let report = [checkout("a", 0), checkout("b", 2)];
    db::set_checkouts(&db, s, &report, true, false, Utc::now())
        .await
        .unwrap();
    assert_eq!(
        held(db.clone()).await,
        [(
            s,
            vec![
                HoldReason::NoFinalReport(MissingReport::NotFinal),
                HoldReason::Unpushed(vec!["b".to_owned()])
            ]
        )]
    );
    db::set_checkouts(&db, s, &report, true, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(
        held(db.clone()).await,
        [(s, vec![HoldReason::Unpushed(vec!["b".to_owned()])])]
    );
    db::set_checkouts(&db, s, &[checkout("a", 0)], true, true, Utc::now())
        .await
        .unwrap();
    assert!(held(db.clone()).await.is_empty(), "due to be archived");
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert_eq!(held(db.clone()).await, [(s, vec![HoldReason::Question])]);
    db::forget_question(&db, question).await.unwrap();
    sqlx::query(
        "insert into session_waits (id, session_id, reason, until) values ($1, $2, 'ci', now() + interval '1 day')",
    )
    .bind(Uuid::now_v7())
    .bind(s)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(held(db.clone()).await, [(s, vec![HoldReason::Waiting])]);
    db::set_pinned(&db, s, true).await.unwrap();
    assert!(held(db.clone()).await.is_empty(), "the owner's hold");

    // One held after its autopilot run isn't checked, so that's what holds it.
    let r = session(&db, "dev").await;
    db::set_phase(&db, r, Phase::Parked).await.unwrap();
    let graph = Uuid::now_v7();
    sqlx::query("insert into work_graphs (id, owner, name) values ($1, 'dev', 'g')")
        .bind(graph)
        .execute(&db)
        .await
        .unwrap();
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
    sqlx::query("update sessions set autopilot_run = $2 where id = $1")
        .bind(r)
        .bind(run)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        held(db.clone()).await,
        [(r, vec![HoldReason::HeldAfterRun])]
    );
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

#[sqlx::test]
async fn a_status_is_kept_until_the_session_declares_itself_done_or_is_archived(db: PgPool) {
    let s = session(&db, "dev").await;
    let status = |db: PgPool| async move {
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .status
    };
    assert!(status(db.clone()).await.is_none());
    assert!(
        !db::set_status(&db, s, None).await.unwrap(),
        "nothing to clear"
    );

    assert!(
        db::set_status(&db, s, Some("Wiring the API"))
            .await
            .unwrap()
    );
    assert_eq!(status(db.clone()).await.unwrap().text, "Wiring the API");
    // Taking back a declaration that it's done leaves it be.
    db::set_finished(&db, s, None).await.unwrap();
    assert!(status(db.clone()).await.is_some());
    // The summary takes its place.
    db::set_finished(&db, s, Some("Built it")).await.unwrap();
    assert!(status(db.clone()).await.is_none());

    db::set_status(&db, s, Some("Waiting on review"))
        .await
        .unwrap();
    db::set_archived(&db, s).await.unwrap();
    assert!(status(db.clone()).await.is_none());
    db::set_status(&db, s, Some("Back at it")).await.unwrap();
    assert!(db::set_status(&db, s, None).await.unwrap());
    assert!(status(db.clone()).await.is_none());
}

#[sqlx::test]
async fn a_plan_is_kept_and_says_when_it_changed(db: PgPool) {
    let s = session(&db, "dev").await;
    let plan = api::PlanProgress {
        done: 1,
        total: 3,
        current: Some("Write the tests".into()),
    };
    assert!(db::set_plan(&db, s, Some(&plan)).await.unwrap());
    assert!(
        !db::set_plan(&db, s, Some(&plan)).await.unwrap(),
        "the same plan"
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.to_api().plan, Some(plan));
    assert!(db::set_plan(&db, s, None).await.unwrap());
    assert!(
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .plan
            .is_none()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn what_sessions_wait_on_is_read_for_all_of_them_at_once(db: PgPool) {
    let (s, other, quiet) = (
        session(&db, "dev").await,
        session(&db, "dev").await,
        session(&db, "dev").await,
    );
    db::insert_highlight(&db, s, "one").await.unwrap();
    db::insert_highlight(&db, s, "two").await.unwrap();
    db::insert_highlight(&db, other, "three").await.unwrap();
    for status in [ProposalStatus::Pending, ProposalStatus::Approved] {
        db::insert_proposal(&db, other, "github.pr.create", status, &json!({}))
            .await
            .unwrap();
    }
    crate::secrets::insert(
        &db,
        crate::secrets::NewSecretRequest {
            session: s,
            sealer: "sops",
            repo: "o/r",
            path: "x.yaml",
            format: "yaml",
            template: "a: '{{secret:A}}'\n",
            fields: json!([]),
            keys: json!({}),
        },
    )
    .await
    .unwrap();
    db::set_read_seq(&db, s, "dev", 7).await.unwrap();
    db::set_read_seq(&db, other, "someone-else", 9)
        .await
        .unwrap();

    let extras = db::session_extras(&db, &[s, other, quiet, Uuid::new_v4()], "dev")
        .await
        .unwrap();
    assert_eq!(extras.len(), 3, "a session that doesn't exist is left out");
    assert_eq!(
        extras[&s],
        db::SessionExtras {
            read_seq: Some(7),
            highlights: 2,
            secrets: 1,
            proposals: 0,
        }
    );
    assert_eq!(
        extras[&other],
        db::SessionExtras {
            read_seq: None,
            highlights: 1,
            secrets: 0,
            proposals: 1,
        },
        "only the owner's read position, and only pending proposals"
    );
    assert_eq!(extras[&quiet], db::SessionExtras::default());
}

#[sqlx::test]
async fn a_sessions_work_item_counts_its_parts(db: PgPool) {
    let s = session(&db, "dev").await;
    let (graph, item) = (Uuid::new_v4(), Uuid::new_v4());
    sqlx::query("insert into work_graphs (id, owner, name) values ($1, 'dev', 'plan')")
        .bind(graph)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("insert into work_items (id, graph_id, title, rank, state) values ($1, $2, 'Item', 1, 'active')")
        .bind(item)
        .bind(graph)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "insert into work_links (id, item_id, kind, target, role) values ($1, $2, 'session', $3, 'completes')",
    )
    .bind(Uuid::new_v4())
    .bind(item)
    .bind(s.to_string())
    .execute(&db)
    .await
    .unwrap();
    let unlinked = session(&db, "dev").await;
    let work_item = |db: PgPool| async move {
        let mut items = db::session_work_items(&db, &[unlinked, s], "dev")
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "only the linked session's");
        items.remove(&s).unwrap()
    };
    assert_eq!(work_item(db.clone()).await.parts, None, "no parts");

    for (rank, state) in ["done", "open", "dropped", "done"].into_iter().enumerate() {
        sqlx::query(
            "insert into work_items (id, graph_id, parent_id, title, rank, state) values ($1, $2, $3, 'Part', $4, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(graph)
        .bind(item)
        .bind(rank as f64)
        .bind(state)
        .execute(&db)
        .await
        .unwrap();
    }
    assert_eq!(
        work_item(db.clone()).await.parts,
        Some(api::Parts { done: 2, total: 3 }),
        "a dropped part doesn't count"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn proposals_sent_back_to_archived_sessions_are_withdrawn(db: PgPool) {
    let archived = session(&db, "dev").await;
    let live = session(&db, "dev").await;
    let propose = |session, status| {
        let db = db.clone();
        async move {
            db::insert_proposal(&db, session, "github.pr.create", status, &json!({}))
                .await
                .unwrap()
        }
    };
    let sent_back = propose(archived, ProposalStatus::InReview).await;
    db::move_proposal(
        &db,
        sent_back.id,
        ProposalStatus::InReview,
        ProposalStatus::ChangesRequested,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let pending = propose(archived, ProposalStatus::Pending).await;
    let live_sent_back = propose(live, ProposalStatus::InReview).await;
    db::move_proposal(
        &db,
        live_sent_back.id,
        ProposalStatus::InReview,
        ProposalStatus::ChangesRequested,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    db::set_archived(&db, archived).await.unwrap();

    let withdrawn = db::withdraw_sent_back_of_archived(&db).await.unwrap();
    assert_eq!(
        withdrawn.iter().map(|p| p.id).collect::<Vec<_>>(),
        [sent_back.id]
    );
    assert_eq!(withdrawn[0].status, ProposalStatus::Withdrawn);
    assert_eq!(withdrawn[0].decided_by.as_deref(), Some("sloppod"));
    // What the user can still approve stays, as does what a live session can still answer.
    let status = |id| {
        let db = db.clone();
        async move { db::get_proposal(&db, id).await.unwrap().unwrap().status }
    };
    assert_eq!(status(pending.id).await, ProposalStatus::Pending);
    assert_eq!(
        status(live_sent_back.id).await,
        ProposalStatus::ChangesRequested
    );
    assert!(
        db::withdraw_sent_back_of_archived(&db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_live_fields_are_served_from_its_row_while_the_replica_that_stored_them_lives(
    db: PgPool,
) {
    let id = session(&db, "dev").await;
    let shown =
        |db: PgPool| async move { db::get_session(&db, id).await.unwrap().unwrap().to_api() };
    let nothing = shown(db.clone()).await;
    assert_eq!(
        (
            nothing.commands,
            nothing.doing,
            nothing.queued,
            nothing.waiting.questions
        ),
        (None, None, 0, 0)
    );

    let replica = Uuid::now_v7();
    crate::replicas::register(&db, replica, None).await.unwrap();
    let fields = db::LiveFields {
        questions: 1,
        permissions: 2,
        commands: Some(3),
        command_lines: vec!["cargo test".into()],
        doing: Some(api::Doing {
            kind: api::DoingKind::Tool,
            text: "Terminal".into(),
            at: "2026-12-09T10:00:00Z".into(),
        }),
        queued: 4,
        heard_at: Some("2026-12-09T10:01:00Z".into()),
    };
    db::set_live(&db, id, Some(replica), 1, &fields)
        .await
        .unwrap();
    let live = shown(db.clone()).await;
    assert_eq!(
        (
            live.waiting.questions,
            live.waiting.permissions,
            live.commands,
            live.queued
        ),
        (1, 2, Some(3), 4)
    );
    assert_eq!(live.command_lines, ["cargo test"]);
    assert_eq!(live.doing, fields.doing);
    assert_eq!(live.heard_at, fields.heard_at);

    // What a replica that's gone stored is no longer what's live.
    sqlx::query(
        "update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1",
    )
    .bind(replica)
    .execute(&db)
    .await
    .unwrap();
    let gone = shown(db.clone()).await;
    assert_eq!((gone.commands, gone.doing, gone.queued), (None, None, 0));

    // Stored again, it replaces what was there.
    db::set_live(&db, id, None, 2, &db::LiveFields::default())
        .await
        .unwrap();
    assert_eq!(shown(db.clone()).await.commands, None);
    db::set_live(&db, id, None, 3, &fields).await.unwrap();
    assert_eq!(shown(db.clone()).await.commands, Some(3));

    // Clearing what an older store wrote leaves what a newer one did; clearing the newest takes it.
    db::clear_live(&db, id, None, 2).await.unwrap();
    assert_eq!(shown(db.clone()).await.commands, Some(3));
    db::clear_live(&db, id, Some(replica), 3).await.unwrap();
    assert_eq!(
        shown(db.clone()).await.commands,
        Some(3),
        "another replica's"
    );
    db::clear_live(&db, id, None, 3).await.unwrap();
    assert_eq!(shown(db).await.commands, None);
}

#[test]
fn the_live_fields_count_for_as_long_as_a_replica_lives() {
    let dead = crate::replicas::DEAD_AFTER.as_secs();
    assert!(
        db::SESSION_COLUMNS.contains(&format!("interval '{dead} seconds'")),
        "SESSION_COLUMNS takes a replica for dead after {dead} seconds, as `replicas::DEAD_AFTER` does"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_approval_holds_to_the_payload_it_was_made_on(db: PgPool) {
    let s = session(&db, "dev").await;
    let seen = json!({"head_sha": "aaa"});
    let id = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({"head_sha": "bbb"}),
    )
    .await
    .unwrap()
    .id;
    let approve = |was: &Value| {
        let db = db.clone();
        let was = was.clone();
        async move {
            db::decide_proposal_as_seen(
                &db,
                id,
                Some(&was),
                ProposalStatus::Approved,
                Some(&was),
                None,
                "dev",
            )
            .await
            .unwrap()
        }
    };
    assert!(
        approve(&seen).await.is_none(),
        "followed to another head since"
    );
    let approved = approve(&json!({"head_sha": "bbb"})).await.unwrap();
    assert_eq!(approved.status, ProposalStatus::Approved);
    assert_eq!(
        approved.to_api().version,
        Some(db::proposal_version(&json!({"head_sha": "bbb"})))
    );
    assert_ne!(
        db::proposal_version(&seen),
        db::proposal_version(&approved.payload)
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_rejection_keeps_the_payload_the_proposal_followed_to(db: PgPool) {
    let s = session(&db, "dev").await;
    let id = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({"head_sha": "aaa"}),
    )
    .await
    .unwrap()
    .id;
    // Followed to a push after the rejection read it.
    let pushed = json!({"head_sha": "bbb"});
    db::move_proposal(
        &db,
        id,
        ProposalStatus::Pending,
        ProposalStatus::Pending,
        Some(&pushed),
    )
    .await
    .unwrap()
    .unwrap();
    let rejected = db::decide_proposal_as_seen(
        &db,
        id,
        None,
        ProposalStatus::Rejected,
        None,
        Some("not now"),
        "dev",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(rejected.status, ProposalStatus::Rejected);
    assert_eq!(rejected.payload, pushed);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_verdict_is_recorded_with_what_its_check_found_or_not_at_all(db: PgPool) {
    let s = session(&db, "dev").await;
    let id = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"head_sha": "aaa"}),
    )
    .await
    .unwrap()
    .id;
    db::start_review_round(&db, id, "aaa", None).await.unwrap();
    let failed = db::finish_review_round_checked(
        &db,
        id,
        "pass",
        "fine",
        &json!([]),
        &json!([]),
        |_| async {
            Err::<(Option<Value>, Option<ProposalStatus>, ()), _>(anyhow::anyhow!("GitHub is down"))
        },
    )
    .await;
    assert!(failed.is_err());
    assert_eq!(
        db::reviews(&db, id).await.unwrap()[0].verdict,
        None,
        "a failed check records nothing, to submit again"
    );

    let (review, row, note) = db::finish_review_round_checked(
        &db,
        id,
        "pass",
        "fine",
        &json!([]),
        &json!([]),
        |current| async move {
            assert_eq!(current.payload["head_sha"], "aaa");
            Ok((None, Some(ProposalStatus::ChangesRequested), "pushed"))
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(review.verdict.as_deref(), Some("pass"));
    assert_eq!(row.status, ProposalStatus::ChangesRequested);
    assert_eq!(note, "pushed");
    assert!(
        db::finish_review_round_checked(
            &db,
            id,
            "pass",
            "again",
            &json!([]),
            &json!([]),
            |_| async { Ok((None, None, ())) },
        )
        .await
        .unwrap()
        .is_none(),
        "no round runs, and it isn't in review"
    );

    // A base that merged with the change intact keeps the verdict, on the new pins.
    let id = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"base": "a", "head_sha": "aaa"}),
    )
    .await
    .unwrap()
    .id;
    db::start_review_round(&db, id, "aaa", None).await.unwrap();
    let followed = json!({"base": "main", "head_sha": "bbb"});
    let (_, row, ()) =
        db::finish_review_round_checked(&db, id, "pass", "fine", &json!([]), &json!([]), |_| {
            let followed = followed.clone();
            async move { Ok((Some(followed), None, ())) }
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.status,
        ProposalStatus::InReview,
        "the caller moves it on"
    );
    assert_eq!(row.payload, followed);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_update_during_a_round_replaces_only_what_it_read(db: PgPool) {
    let author = session(&db, "dev").await;
    let p = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({"title": "a", "head_sha": "aaa"}),
    )
    .await
    .unwrap()
    .id;
    let edit = |before: &'static str, after: &'static str| {
        let db = db.clone();
        async move {
            db::replace_payload_in_review(
                &db,
                p,
                &json!({"title": before, "head_sha": "aaa"}),
                &json!({"title": after, "head_sha": "aaa"}),
            )
            .await
            .unwrap()
        }
    };
    assert!(edit("a", "b").await.is_none(), "no round is running");
    db::start_review_round(&db, p, "aaa", None).await.unwrap();
    assert!(!db::running_round_edited(&db, p).await.unwrap());
    assert_eq!(edit("a", "b").await.unwrap().payload["title"], "b");
    assert!(db::running_round_edited(&db, p).await.unwrap());
    // The runtime pinned it again meanwhile: the author's stale read doesn't overwrite that.
    assert!(edit("a", "c").await.is_none());
    // A verdict recorded first: the update would slip past what it judged.
    db::finish_review_round(&db, p, "pass", "Fine.", &json!([]), &json!([]))
        .await
        .unwrap()
        .unwrap();
    assert!(edit("b", "c").await.is_none(), "the round has its verdict");
    // Its next round takes the saved update as new.
    assert!(db::reviews(&db, p).await.unwrap()[0].edited);
    assert!(!db::running_round_edited(&db, p).await.unwrap());
}

/// A rejection with line comments holds only to the version the user saw, and keeps its comments with the proposal.
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_rejection_with_comments_keeps_them_and_holds_to_the_version_seen(db: PgPool) {
    let s = session(&db, "dev").await;
    let seen = json!({"head_sha": "a"});
    let comments = json!([{"id": "c1", "path": "a.rs", "side": "new", "line": 1, "body": "x"}]);
    let id = db::insert_proposal(&db, s, "github.pr.create", ProposalStatus::Pending, &seen)
        .await
        .unwrap()
        .id;
    let moved = json!({"head_sha": "b"});
    assert!(
        db::reject_with_comments(&db, id, &moved, Some("no"), &comments, "dev")
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::change_requests(&db, id).await.unwrap().is_empty());

    let row = db::reject_with_comments(&db, id, &seen, Some("no"), &comments, "dev")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, ProposalStatus::Rejected);
    assert_eq!(row.reason.as_deref(), Some("no"));
    let kept = db::change_requests(&db, id).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].version, db::proposal_version(&seen));
    assert_eq!(
        (kept[0].note.as_deref(), &kept[0].comments),
        (Some("no"), &comments)
    );
    assert!(kept[0].answered_at.is_some(), "nothing waits on it");
    // Not twice: it isn't pending any more.
    assert!(
        db::reject_with_comments(&db, id, &seen, None, &comments, "dev")
            .await
            .unwrap()
            .is_none()
    );
}

/// After a rollback, the previous release reads rows a newer one wrote (docs/deploy.md, "Rolling back"): a session of a
/// kind, review policy or phase it doesn't know is left out of the lists, rather than failing them for every other
/// session, or being read as a phase the runtime would act on (`starting` places its pod).
#[sqlx::test(migrator = "db::MIGRATOR")]
async fn lists_skip_a_session_a_newer_release_wrote(db: PgPool) {
    let known = session(&db, "dev").await;
    let mut newer = Vec::new();
    for (column, value) in [
        ("kind", "planner"),
        ("review", "sometimes"),
        ("phase", "hibernating"),
    ] {
        let id = session(&db, "dev").await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update sessions set {column} = $2 where id = $1"
        )))
        .bind(id)
        .bind(value)
        .execute(&db)
        .await
        .unwrap();
        newer.push(id);
    }

    let ids = |rows: Vec<db::SessionRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(db::active_sessions(&db).await.unwrap()), vec![known]);
    // The sweep that claims sessions nobody owns (ADR 38) carries on with the others.
    let unowned = crate::owners::unowned(&db, Utc::now() + Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(ids(unowned), vec![known]);
    // `list_sessions` lists work sessions, so the one of another kind isn't in it anyway.
    assert_eq!(
        ids(db::list_sessions(&db, "dev").await.unwrap()),
        vec![known]
    );
    // Read on its own, such a session is an error for that session only.
    for &id in &newer {
        assert!(db::get_session(&db, id).await.is_err());
    }
    assert!(db::get_session(&db, known).await.unwrap().is_some());
    // Where leaving one out would act on it wrongly, the list fails instead: its volume would look like nobody's, or
    // deleting its parent would leave it running.
    let mut all = newer.clone();
    all.push(known);
    assert!(db::sessions_by_id(&db, &all).await.is_err());
    let parent = session(&db, "dev").await;
    sqlx::query("update sessions set parent_id = $1 where id = $2")
        .bind(parent)
        .bind(newer[2])
        .execute(&db)
        .await
        .unwrap();
    assert!(db::descendants(&db, parent).await.is_err());
    // A purge doesn't claim one, which would leave it neither restorable nor purged.
    sqlx::query("update sessions set deleted_at = now() - interval '30 days' where id = any($1)")
        .bind(&all)
        .execute(&db)
        .await
        .unwrap();
    let claimed = db::claim_purges(&db, Duration::days(7), None)
        .await
        .unwrap();
    assert_eq!(ids(claimed), vec![known]);
    let unclaimed: i64 = sqlx::query_scalar(
        "select count(*) from sessions where id = any($1) and purge_started_at is null",
    )
    .bind(&newer)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(unclaimed, 3);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn lists_skip_a_proposal_whose_status_a_newer_release_wrote(db: PgPool) {
    let s = session(&db, "dev").await;
    let known = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    let newer = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    sqlx::query("update proposals set status = 'deferred' where id = $1")
        .bind(newer)
        .execute(&db)
        .await
        .unwrap();

    let listed = db::list_proposals(&db, "dev", None, None).await.unwrap();
    assert_eq!(listed.iter().map(|p| p.id).collect::<Vec<_>>(), vec![known]);
    assert!(db::get_proposal(&db, newer).await.is_err());
}

#[test]
fn an_unknown_phase_is_an_error() {
    assert_eq!("parked".parse::<Phase>(), Ok(Phase::Parked));
    assert!("hibernating".parse::<Phase>().is_err());
    for phase in Phase::ALL {
        assert_eq!(phase.as_str().parse::<Phase>(), Ok(*phase));
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn session_storage_names_what_holds_each_parked_session_from_archiving(db: PgPool) {
    use sloppod_protocol::link::Checkout;
    let later = Some(Utc::now() + Duration::minutes(1));
    let checkout = |uncommitted, unpushed| Checkout {
        path: "repo".to_owned(),
        head: Some("abc".to_owned()),
        uncommitted,
        unpushed,
        branches: Vec::new(),
        stashes: 0,
    };
    let s = session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    db::set_disk(&db, s, 3, 10).await.unwrap();
    // The hold named for `s`, checked against whether it's due: `due` exactly when archiving would take it.
    let hold = |db: PgPool, quiet_since: Option<DateTime<Utc>>| async move {
        let rows = db::session_storage(&db, quiet_since).await.unwrap();
        let row = rows.iter().find(|r| r.phase == "parked").unwrap().clone();
        let due = !db::due_for_archive(&db, quiet_since, None)
            .await
            .unwrap()
            .is_empty();
        assert_eq!(row.hold == "due" || row.hold == "archiving", due, "{row:?}");
        row
    };
    let row = hold(db.clone(), later).await;
    assert_eq!(
        row,
        db::SessionStorage {
            phase: "parked".to_owned(),
            hold: "never_reported".to_owned(),
            sessions: 1,
            reported: 1,
            disk_size: 10,
            disk_used: 3,
        }
    );
    db::set_checkouts(&db, s, &[checkout(false, 0)], false, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "incomplete");
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, false, Utc::now())
        .await
        .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "not_final");
    db::set_checkouts(&db, s, &[checkout(false, 1)], true, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "unpushed");
    db::set_checkouts(&db, s, &[checkout(false, 0)], true, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "due");
    assert_eq!(
        hold(db.clone(), Some(Utc::now() - Duration::minutes(1)))
            .await
            .hold,
        "quiet"
    );
    assert_eq!(hold(db.clone(), None).await.hold, "quiet", "turned off");
    // A question open holds it until it's answered, whose answer wakes it.
    let question = Uuid::now_v7();
    db::save_question(&db, s, question, &json!([]))
        .await
        .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "question");
    db::forget_question(&db, question).await.unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "due");
    sqlx::query(
        "insert into session_waits (id, session_id, reason, until) values ($1, $2, 'r', now() + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind(s)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "waiting");
    db::set_pinned(&db, s, true).await.unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "pinned");
    db::request_archive(&db, s).await.unwrap();
    assert_eq!(hold(db.clone(), later).await.hold, "archiving");

    // Others by phase, without a hold; an archived one's volume is gone.
    let idle = session(&db, "dev").await;
    db::set_phase(&db, idle, Phase::Idle).await.unwrap();
    db::set_archived(&db, s).await.unwrap();
    let rows = db::session_storage(&db, later).await.unwrap();
    assert_eq!(
        rows,
        [db::SessionStorage {
            phase: "idle".to_owned(),
            hold: "none".to_owned(),
            sessions: 1,
            reported: 0,
            disk_size: 0,
            disk_used: 0,
        }]
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proposal_says_why_it_is_unreviewed_until_a_round_starts_again(db: PgPool) {
    let s = session(&db, "dev").await;
    let unreviewed = |row: &db::ProposalRow| row.to_api().unreviewed;
    // Filed unreviewed, it says why from the start.
    let filed = db::insert_proposal_unreviewed(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::Pending,
        &json!({}),
        Some("no ChatGPT login"),
    )
    .await
    .unwrap();
    assert_eq!(unreviewed(&filed).as_deref(), Some("no ChatGPT login"));

    let p = db::insert_proposal(
        &db,
        s,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap();
    assert_eq!(unreviewed(&p), None);
    // Handed over with its reason in one write, and only from review.
    let handed = db::send_on_unreviewed(&db, p.id, "the round took over 30 minutes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(handed.status, ProposalStatus::Pending);
    assert_eq!(
        unreviewed(&handed).as_deref(),
        Some("the round took over 30 minutes")
    );
    assert!(
        db::send_on_unreviewed(&db, p.id, "again")
            .await
            .unwrap()
            .is_none()
    );
    db::start_review_round(&db, p.id, "aaa", None)
        .await
        .unwrap();
    let again = db::get_proposal(&db, p.id).await.unwrap().unwrap();
    assert_eq!(again.unreviewed, None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_streak_of_stalled_review_rounds_is_counted_back_to_the_last_verdict(db: PgPool) {
    let s = session(&db, "dev").await;
    let elsewhere = session(&db, "someone").await;
    let proposal = |session| {
        let db = db.clone();
        async move {
            db::insert_proposal(
                &db,
                session,
                "github.pr.create",
                ProposalStatus::InReview,
                &json!({}),
            )
            .await
            .unwrap()
            .id
        }
    };
    let verdict = |session, verdict: &'static str| {
        let db = db.clone();
        let proposal = proposal(session);
        async move {
            let p = proposal.await;
            db::start_review_round(&db, p, "aaa", None).await.unwrap();
            db::finish_review_round(&db, p, verdict, "Fine.", &json!([]), &json!([]))
                .await
                .unwrap();
        }
    };
    // The streak this stall makes, looking at no more than 4.
    let stall = |owner: &'static str, session| {
        let db = db.clone();
        let proposal = proposal(session);
        async move {
            let p = proposal.await;
            let streak =
                db::record_review_stall(&db, p, 1, owner, "the round took over 30 minutes", 4)
                    .await
                    .unwrap()
                    .expect("kept");
            // Kept once a round.
            assert_eq!(
                db::record_review_stall(&db, p, 1, owner, "again", 4)
                    .await
                    .unwrap(),
                None
            );
            streak
        }
    };

    verdict(s, "pass").await;
    assert_eq!(stall("dev", s).await, 1);
    assert_eq!(stall("dev", s).await, 2);
    // Another owner's rounds are theirs.
    assert_eq!(stall("someone", elsewhere).await, 1);
    verdict(elsewhere, "pass").await;
    // A third and a fourth at once: each counts the streak it makes, so one of them is the third.
    let (a, b) = tokio::join!(tokio::spawn(stall("dev", s)), tokio::spawn(stall("dev", s)));
    let mut made = [a.unwrap(), b.unwrap()];
    made.sort();
    assert_eq!(made, [3, 4]);
    // Counted only as far as asked.
    assert_eq!(stall("dev", s).await, 4);

    // A verdict breaks it.
    verdict(s, "changes").await;
    assert_eq!(stall("dev", s).await, 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_refused_login_comes_off_a_grant_unless_it_is_the_last(db: PgPool) {
    let s = session(&db, "dev").await;
    let (a, b) = (Uuid::now_v7().to_string(), Uuid::now_v7().to_string());
    let id = db::grant(
        &db,
        s,
        &sloppod_contracts::Grant::new("codex", json!({"credentials": [a, b]})),
        None,
    )
    .await
    .unwrap();
    let accounts = || async {
        db::session_grant(&db, s, id).await.unwrap().unwrap().params["credentials"].clone()
    };
    assert_eq!(
        db::drop_grant_credential(&db, s, "codex", &a)
            .await
            .unwrap(),
        Some(1)
    );
    assert_eq!(accounts().await, json!([b]));
    // One it doesn't name, or the last one left, stays.
    assert_eq!(
        db::drop_grant_credential(&db, s, "codex", &a)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        db::drop_grant_credential(&db, s, "codex", &b)
            .await
            .unwrap(),
        None
    );
    assert_eq!(accounts().await, json!([b]));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_highlight_the_runtime_repeats_is_said_once_until_seen(db: PgPool) {
    let s = session(&db, "dev").await;
    let text = "Reviews can't run.";
    let first = db::insert_highlight_once(&db, s, text).await.unwrap();
    assert!(first.is_some());
    assert!(
        db::insert_highlight_once(&db, s, text)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db::insert_highlight_once(&db, s, "Something else.")
            .await
            .unwrap()
            .is_some()
    );
    // Nor on another of the owner's sessions; another owner hears it themselves.
    let mine = session(&db, "dev").await;
    assert!(
        db::insert_highlight_once(&db, mine, text)
            .await
            .unwrap()
            .is_none()
    );
    let theirs = session(&db, "someone").await;
    assert!(
        db::insert_highlight_once(&db, theirs, text)
            .await
            .unwrap()
            .is_some()
    );
    // One on a session deleted since doesn't count: the user can't see it there.
    let gone = session(&db, "gone").await;
    let shown = db::insert_highlight_once(&db, gone, text).await.unwrap();
    assert!(shown.is_some());
    db::mark_deleted(&db, gone).await.unwrap();
    let active = session(&db, "gone").await;
    assert!(
        db::insert_highlight_once(&db, active, text)
            .await
            .unwrap()
            .is_some()
    );
    db::mark_highlight_seen(&db, s, first.unwrap().id)
        .await
        .unwrap();
    assert!(
        db::insert_highlight_once(&db, s, text)
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_proposal_is_marked_unreviewed_only_with_the_move_that_sends_it_on(db: PgPool) {
    let s = session(&db, "dev").await;
    let insert = |status| {
        let db = db.clone();
        async move {
            db::insert_proposal(&db, s, "github.pr.create", status, &json!({"title": "a"}))
                .await
                .unwrap()
                .id
        }
    };
    let skipped = |id| {
        let db = db.clone();
        async move {
            db::get_proposal(&db, id)
                .await
                .unwrap()
                .unwrap()
                .review_skipped
        }
    };

    // An author's request past the last round that's refused (nothing new) leaves the reviewed version unmarked.
    let pending = insert(ProposalStatus::Pending).await;
    let refused = db::follow_while_undecided_marking(&db, pending, true, |_row| async {
        Err::<Option<(ProposalStatus, Value, ())>, _>(anyhow::anyhow!("nothing new"))
    })
    .await;
    assert!(refused.is_err());
    assert!(!skipped(pending).await);

    // One that sends a new version on marks it in the same write.
    let (row, _, ()) = db::follow_while_undecided_marking(&db, pending, true, |_row| async {
        Ok(Some((ProposalStatus::Pending, json!({"title": "b"}), ())))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(row.review_skipped);

    // Following without marking keeps the mark as it was, and a held one isn't marked.
    let held = insert(ProposalStatus::ChangesRequested).await;
    let (row, _, ()) = db::follow_while_undecided_marking(&db, held, true, |_row| async {
        Ok(Some((
            ProposalStatus::ChangesRequested,
            json!({"title": "c"}),
            (),
        )))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(!row.review_skipped);

    // A stalled round sends it on marked, and only while it's in review.
    let in_review = insert(ProposalStatus::InReview).await;
    let row = db::send_on_unreviewed(&db, in_review, "the round took over 30 minutes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.status, row.review_skipped),
        (ProposalStatus::Pending, true)
    );
    assert!(
        db::send_on_unreviewed(&db, in_review, "the round took over 30 minutes")
            .await
            .unwrap()
            .is_none()
    );

    // A round starting clears it.
    db::set_review_skipped(&db, in_review, false).await.unwrap();
    assert!(!skipped(in_review).await);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_pushed_to_its_own_branches_or_those_posted_for_it(db: PgPool) {
    use crate::pushes::{admit_push, now, session_pushed_since};
    let s = session(&db, "alice").await;
    let other = session(&db, "alice").await;
    let since = now(&db).await.unwrap();
    let pushed = || session_pushed_since(&db, s, "sloppod/aaaaaaaa", since);
    assert!(pushed().await.unwrap().is_none());
    admit_push(&db, "O/r", "sloppod/aaaaaaaab", "0")
        .await
        .unwrap();
    admit_push(&db, "o/r", "main", "0").await.unwrap();
    assert!(
        pushed().await.unwrap().is_none(),
        "another branch with its name as a prefix, or one not its own"
    );
    admit_push(&db, "o/r", "sloppod/aaaaaaaa-two", "0")
        .await
        .unwrap();
    assert!(pushed().await.unwrap().is_some());

    let since = now(&db).await.unwrap();
    let pushed = || session_pushed_since(&db, s, "sloppod/aaaaaaaa", since);
    assert!(pushed().await.unwrap().is_none(), "only pushes since");
    db::post_branch(&db, "alice", "O/R", other, "fix", "main", &["a".into()])
        .await
        .unwrap();
    admit_push(&db, "o/r", "fix", "0").await.unwrap();
    assert!(
        pushed().await.unwrap().is_none(),
        "another session's posted branch"
    );
    db::post_branch(&db, "alice", "O/R", s, "fix", "main", &["a".into()])
        .await
        .unwrap();
    assert!(pushed().await.unwrap().is_some(), "a branch posted for it");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_reviewer_is_never_idle(db: PgPool) {
    let author = session(&db, "dev").await;
    let p = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    let reviewer = Uuid::now_v7();
    db::insert_review_session(
        &db,
        NewSessionRow {
            id: reviewer,
            owner: "dev",
            title: "Review: test",
            custom_title: true,
            pending_prompt: "",
            agent: "codex",
            kind: SessionKind::Review,
            review: ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &[],
        },
        p,
    )
    .await
    .unwrap();
    // Made and linked at once: the sweep of kept reviewers, on any replica, never finds it unlinked and retires it.
    assert_eq!(
        db::reviewed_proposal(&db, reviewer)
            .await
            .unwrap()
            .map(|p| p.id),
        Some(p)
    );
    assert!(
        !db::idle_review_sessions(&db, Utc::now() - Duration::hours(24))
            .await
            .unwrap()
            .contains(&reviewer)
    );
    assert!(!db::retire_reviewer(&db, reviewer).await.unwrap());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_reviewer_whose_link_fails_is_never_made(db: PgPool) {
    let author = session(&db, "dev").await;
    let p = db::insert_proposal(
        &db,
        author,
        "github.pr.create",
        ProposalStatus::InReview,
        &json!({}),
    )
    .await
    .unwrap()
    .id;
    sqlx::raw_sql(
        "create function refuse_link() returns trigger language plpgsql as \
         $$ begin raise exception 'link refused'; end $$; \
         create trigger refuse_link before update of review_session_id on proposals \
         for each row execute function refuse_link();",
    )
    .execute(&db)
    .await
    .unwrap();
    let reviewer = Uuid::now_v7();
    let made = db::insert_review_session(
        &db,
        NewSessionRow {
            id: reviewer,
            owner: "dev",
            title: "Review: test",
            custom_title: true,
            pending_prompt: "",
            agent: "codex",
            kind: SessionKind::Review,
            review: ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &[],
        },
        p,
    )
    .await;
    assert!(made.is_err());
    // Committed before its link, it would be there for a sweep to find unlinked.
    assert!(db::get_session(&db, reviewer).await.unwrap().is_none());
}
