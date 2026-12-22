//! Tests of the dashboard's queries (#137) against a real Postgres.

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::dashboard;
use crate::db;
use crate::test_util::*;
use sloppod_protocol::api::Phase;

async fn proposal(
    db: &PgPool,
    session: Uuid,
    kind: &str,
    status: &str,
    payload: Value,
    result: Option<Value>,
    ago: Duration,
) -> Uuid {
    let id = Uuid::new_v4();
    let at = Utc::now() - ago;
    sqlx::query(
        "insert into proposals (id, session_id, kind, status, payload, result, created_at, decided_at) \
         values ($1, $2, $3, $4, $5, $6, $7, case when $4 in ('executed', 'failed') then $7 end)",
    )
    .bind(id)
    .bind(session)
    .bind(kind)
    .bind(status)
    .bind(payload)
    .bind(result)
    .bind(at)
    .execute(db)
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_visit_ends_once_the_user_has_been_away_for_a_while(db: PgPool) {
    assert_eq!(dashboard::seen(&db, "dev").await.unwrap(), None);
    // Seen again soon after: the same visit.
    assert_eq!(dashboard::seen(&db, "dev").await.unwrap(), None);
    assert_eq!(dashboard::last_visit(&db, "dev").await.unwrap(), None);

    // Away for two hours: the visit before this one ended when they were last seen.
    let left = Utc::now() - Duration::hours(2);
    sqlx::query("update user_settings set seen_at = $1 where owner = 'dev'")
        .bind(left)
        .execute(&db)
        .await
        .unwrap();
    let last = dashboard::seen(&db, "dev").await.unwrap().unwrap();
    assert!((last - left).num_milliseconds().abs() < 1);
    // It holds for the rest of this visit.
    assert_eq!(dashboard::seen(&db, "dev").await.unwrap(), Some(last));
    assert_eq!(dashboard::last_visit(&db, "dev").await.unwrap(), Some(last));
    // Another user's are their own.
    assert_eq!(dashboard::last_visit(&db, "other").await.unwrap(), None);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_dashboard_shows_undecided_failed_and_recently_carried_out_proposals(db: PgPool) {
    let s = session(&db, "dev").await;
    let since = Utc::now() - Duration::hours(1);
    let pr = json!({"repo": "o/r", "title": "A change"});
    let pending = proposal(
        &db,
        s,
        "github.pr.create",
        "pending",
        pr.clone(),
        None,
        Duration::minutes(5),
    )
    .await;
    let in_review = proposal(
        &db,
        s,
        "github.pr.create",
        "in_review",
        pr.clone(),
        None,
        Duration::minutes(4),
    )
    .await;
    let executed = proposal(
        &db,
        s,
        "github.pr.create",
        "executed",
        pr.clone(),
        None,
        Duration::minutes(3),
    )
    .await;
    proposal(
        &db,
        s,
        "github.pr.create",
        "executed",
        pr.clone(),
        None,
        Duration::hours(2),
    )
    .await;
    proposal(
        &db,
        s,
        "github.pr.create",
        "rejected",
        pr.clone(),
        None,
        Duration::minutes(2),
    )
    .await;
    // A failure the session followed with another proposal isn't for the user any more; its latest is.
    let other = session(&db, "dev").await;
    proposal(
        &db,
        other,
        "github.issue.create",
        "failed",
        json!({}),
        None,
        Duration::hours(3),
    )
    .await;
    let followed = proposal(
        &db,
        other,
        "github.issue.create",
        "pending",
        json!({}),
        None,
        Duration::hours(2),
    )
    .await;
    let third = session(&db, "dev").await;
    let failed = proposal(
        &db,
        third,
        "github.issue.create",
        "failed",
        json!({}),
        None,
        Duration::days(2),
    )
    .await;
    proposal(
        &db,
        third,
        "github.issue.create",
        "failed",
        json!({}),
        None,
        Duration::days(8),
    )
    .await;
    // A failed merge of a pull request seen merged or closed since isn't for the user any more; one still open is, and
    // so is one closed before the failure (it was reopened).
    for (number, state) in [(7, "MERGED"), (8, "CLOSED"), (9, "OPEN"), (10, "CLOSED")] {
        let s = session(&db, "dev").await;
        db::save_pull_watch(&db, "o/r", number, s, &json!({"state": state}))
            .await
            .unwrap();
    }
    sqlx::query("update pull_watches set updated_at = now() - interval '2 days' where number = 10")
        .execute(&db)
        .await
        .unwrap();
    let mut merges = Vec::new();
    for number in [7, 8, 9, 10] {
        let s = session(&db, "dev").await;
        merges.push(
            proposal(
                &db,
                s,
                "github.pr.merge",
                "failed",
                json!({"repo": "O/r", "number": number}),
                None,
                Duration::days(1),
            )
            .await,
        );
    }
    // Someone else's.
    let theirs = session(&db, "someone").await;
    proposal(
        &db,
        theirs,
        "github.pr.create",
        "pending",
        pr,
        None,
        Duration::minutes(1),
    )
    .await;

    let shown: Vec<Uuid> = dashboard::proposals(&db, "dev", since, None)
        .await
        .unwrap()
        .iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(
        shown,
        [
            failed, merges[2], merges[3], followed, pending, in_review, executed
        ]
    );

    let id = Uuid::new_v4();
    sqlx::query("insert into reviews (proposal_id, round, head_sha, verdict, summary) values ($1, 1, 'a', 'changes', 'One'), ($1, 2, 'b', 'pass', 'Two')")
        .bind(in_review)
        .execute(&db)
        .await
        .unwrap();
    let reviews = dashboard::latest_reviews(&db, &[in_review, pending, id])
        .await
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(
        (reviews[0].round, reviews[0].verdict.as_deref()),
        (2, Some("pass"))
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_failed_proposal_goes_once_its_session_settles_after_it_or_is_archived(db: PgPool) {
    // The failure (a day ago) woke the session; one that settled since has dealt with it.
    let failed = |s| {
        let db = db.clone();
        async move {
            proposal(
                &db,
                s,
                "github.issue.create",
                "failed",
                json!({}),
                None,
                Duration::days(1),
            )
            .await
        }
    };
    let settled_after = session(&db, "dev").await;
    let after = failed(settled_after).await;
    let settled_before = session(&db, "dev").await;
    let before = failed(settled_before).await;
    let declined = session(&db, "dev").await;
    let still = failed(declined).await;
    let archived = session(&db, "dev").await;
    let gone = failed(archived).await;
    let awake = session(&db, "dev").await;
    let open = failed(awake).await;
    // Settling counts once the session parks on it; a park that was declined takes it back.
    for s in [settled_after, settled_before, declined] {
        db::set_phase(&db, s, Phase::Idle).await.unwrap();
        db::set_settled(&db, s, true).await.unwrap();
    }
    for s in [settled_after, settled_before] {
        db::set_phase(&db, s, Phase::Parked).await.unwrap();
    }
    db::set_settled(&db, declined, false).await.unwrap();
    sqlx::query("update sessions set last_settled_at = now() - interval '2 days' where id = $1")
        .bind(settled_before)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update sessions set archived_at = now() where id = $1")
        .bind(archived)
        .execute(&db)
        .await
        .unwrap();

    let shown = |db: PgPool| async move {
        let mut ids: Vec<Uuid> = dashboard::proposals(&db, "dev", Utc::now(), None)
            .await
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        ids.sort();
        ids
    };
    let mut expected = vec![before, still, open];
    expected.sort();
    assert_eq!(shown(db.clone()).await, expected);
    assert!(![after, gone].iter().any(|id| expected.contains(id)));

    // Woken again later (which clears `settled_at`), it has still dealt with that failure.
    db::set_phase(&db, settled_after, Phase::Starting)
        .await
        .unwrap();
    assert_eq!(shown(db.clone()).await, expected);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn failures_since_the_last_visit_come_once_per_session_with_the_latest(db: PgPool) {
    let s = session(&db, "dev").await;
    let quiet = session(&db, "dev").await;
    for (session, title, ago) in [
        (s, "The turn failed", Duration::minutes(30)),
        (s, "The agent exited", Duration::minutes(10)),
        (quiet, "The turn failed", Duration::hours(3)),
    ] {
        sqlx::query("insert into session_failures (session_id, title, at) values ($1, $2, $3)")
            .bind(session)
            .bind(title)
            .bind(Utc::now() - ago)
            .execute(&db)
            .await
            .unwrap();
    }
    dashboard::record_failure(&db, s, "The turn failed", Some("overloaded"))
        .await
        .unwrap();
    let failures = dashboard::failures(&db, "dev", Utc::now() - Duration::hours(1), None)
        .await
        .unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].session_id, s);
    assert_eq!(failures[0].count, 3);
    assert_eq!(failures[0].description.as_deref(), Some("overloaded"));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn merged_pull_requests_of_single_proposals_and_stacks(db: PgPool) {
    let s = session(&db, "dev").await;
    proposal(
        &db,
        s,
        "github.pr.create",
        "executed",
        json!({"repo": "O/R", "title": "One"}),
        Some(json!({"number": 1, "url": "https://github.com/O/R/pull/1"})),
        Duration::hours(1),
    )
    .await;
    proposal(
        &db,
        s,
        "github.stack.create",
        "executed",
        json!({"repo": "o/r", "pull_requests": [{"title": "Bottom"}, {"title": "Top"}]}),
        Some(json!({"pull_requests": [{"number": 2, "url": "u2"}, {"number": 3, "url": "u3"}]})),
        Duration::hours(1),
    )
    .await;
    for (number, state) in [(1, "MERGED"), (2, "OPEN"), (3, "MERGED")] {
        db::save_pull_watch(&db, "o/r", number, s, &json!({"state": state}))
            .await
            .unwrap();
    }
    let merged = dashboard::merged(&db, "dev", Utc::now() - Duration::minutes(5), None)
        .await
        .unwrap();
    let mut seen: Vec<(i64, Option<String>)> =
        merged.iter().map(|m| (m.number, m.title.clone())).collect();
    seen.sort();
    assert_eq!(seen, [(1, Some("One".into())), (3, Some("Top".into()))]);
    assert!(
        dashboard::merged(&db, "dev", Utc::now() + Duration::minutes(1), None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_summary_is_its_finish_else_its_report_else_its_status(db: PgPool) {
    let finished = session(&db, "dev").await;
    let reported = session(&db, "dev").await;
    let busy = session(&db, "dev").await;
    let silent = session(&db, "dev").await;
    sqlx::query(
        "update sessions set status = 'Working on it', status_at = now() where id = any($1)",
    )
    .bind([finished, reported, busy])
    .execute(&db)
    .await
    .unwrap();
    db::set_finished(&db, finished, Some("Done, nothing for you"))
        .await
        .unwrap();
    proposal(
        &db,
        reported,
        "sloppod.session.report",
        "executed",
        json!({"summary": "Old"}),
        None,
        Duration::hours(1),
    )
    .await;
    proposal(
        &db,
        reported,
        "sloppod.session.report",
        "executed",
        json!({"summary": "Fixed; check the docs"}),
        None,
        Duration::minutes(1),
    )
    .await;

    let mut summaries: Vec<(Uuid, String, String)> =
        dashboard::summaries(&db, &[finished, reported, busy, silent])
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.session_id, s.text, s.source))
            .collect();
    summaries.sort();
    let mut expected = vec![
        (
            finished,
            "Done, nothing for you".to_owned(),
            "finish".to_owned(),
        ),
        (
            reported,
            "Fixed; check the docs".to_owned(),
            "report".to_owned(),
        ),
        (busy, "Working on it".to_owned(), "status".to_owned()),
    ];
    expected.sort();
    assert_eq!(summaries, expected);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_runs_view_keeps_to_its_sessions_and_items(db: PgPool) {
    let ours = session(&db, "dev").await;
    let theirs = session(&db, "dev").await;
    let since = Utc::now() - Duration::hours(1);
    for s in [ours, theirs] {
        proposal(
            &db,
            s,
            "github.pr.create",
            "pending",
            json!({"repo": "o/r"}),
            None,
            Duration::minutes(5),
        )
        .await;
        proposal(
            &db,
            s,
            "github.pr.create",
            "executed",
            json!({"repo": "o/r", "title": "Mine"}),
            Some(json!({"number": if s == ours { 1 } else { 2 }, "url": "u"})),
            Duration::minutes(10),
        )
        .await;
        dashboard::record_failure(&db, s, "The turn failed", None)
            .await
            .unwrap();
    }
    db::save_pull_watch(&db, "o/r", 1, ours, &json!({"state": "MERGED"}))
        .await
        .unwrap();
    db::save_pull_watch(&db, "o/r", 2, theirs, &json!({"state": "MERGED"}))
        .await
        .unwrap();
    let only = Some(&[ours][..]);

    let proposals = dashboard::proposals(&db, "dev", since, only).await.unwrap();
    assert_eq!(proposals.len(), 2);
    assert!(proposals.iter().all(|p| p.session_id == ours));
    assert_eq!(
        dashboard::proposals(&db, "dev", since, None)
            .await
            .unwrap()
            .len(),
        4
    );
    let failures = dashboard::failures(&db, "dev", since, only).await.unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].session_id, ours);
    let merged = dashboard::merged(&db, "dev", since, only).await.unwrap();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].number, 1);
    // An empty scope is nothing, not everything.
    assert!(
        dashboard::merged(&db, "dev", since, Some(&[]))
            .await
            .unwrap()
            .is_empty()
    );

    // What the runtime opened for them, with the state it saw.
    let opened = dashboard::opened(&db, &[ours]).await.unwrap();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].number, 1);
    assert_eq!(opened[0].title.as_deref(), Some("Mine"));
    assert_eq!(opened[0].state.as_deref(), Some("MERGED"));
}
