//! Tests of a run's digest (#137): when it's due, what its session is told, and what it writes.

use chrono::{Duration, Utc};
use serde_json::json;
use sloppod_protocol::api::{ReviewPolicy, SessionKind};
use sqlx::PgPool;
use uuid::Uuid;

use super::digest::{self, Report, Reported};
use super::*;

async fn session(db: &PgPool, phase: &str) -> Uuid {
    let id = Uuid::now_v7();
    db::insert_session(
        db,
        db::NewSessionRow {
            id,
            owner: "dev",
            title: "test",
            custom_title: false,
            pending_prompt: "",
            agent: "claude-code",
            kind: SessionKind::Work,
            review: ReviewPolicy::Required,
            model: None,
            repo: None,
            grants: &[],
        },
    )
    .await
    .unwrap();
    set_phase(db, id, phase).await;
    id
}

async fn set_phase(db: &PgPool, session: Uuid, phase: &str) {
    sqlx::query("update sessions set phase = $2 where id = $1")
        .bind(session)
        .bind(phase)
        .execute(db)
        .await
        .unwrap();
}

/// A run on a graph with the digest on, ending in `ends_in`.
async fn run_ending_in(db: &PgPool, ends_in: Duration) -> Run {
    let graph = crate::work::create_graph(db, "dev", &Uuid::now_v7().to_string())
        .await
        .unwrap()
        .id;
    sqlx::query("insert into autopilot_settings (graph_id) values ($1)")
        .bind(graph)
        .execute(db)
        .await
        .unwrap();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, started_at, ends_at) \
         values ($1, $2, 'dev', $3, now() - interval '5 hours', $4) returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(Uuid::now_v7())
    .bind(Utc::now() + ends_in)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn adopt_session(db: &PgPool, run: &Run, phase: &str) -> Uuid {
    let id = session(db, phase).await;
    let start = RunStart {
        id: run.id,
        excluded_paths: default_excluded_paths(),
        auto_approve: true,
    };
    adopt(db, "dev", id, &start, None).await.unwrap();
    id
}

async fn due_ids(db: &PgPool) -> Vec<Uuid> {
    digest::due(db, None)
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_draining_run_is_due_its_digest_once_its_sessions_gave_up_their_slots(db: PgPool) {
    // Not draining yet.
    let run = run_ending_in(&db, Duration::minutes(40)).await;
    let working = adopt_session(&db, &run, "working").await;
    assert!(due_ids(&db).await.is_empty());

    // Draining, with a session still up.
    sqlx::query("update autopilot_runs set ends_at = now() + interval '15 minutes' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(due_ids(&db).await.is_empty());

    // It parked: the digest's margin starts.
    set_phase(&db, working, "parked").await;
    assert_eq!(due_ids(&db).await, [run.id]);

    // Or, with it still up, 10 minutes before the end.
    set_phase(&db, working, "working").await;
    sqlx::query("update autopilot_runs set ends_at = now() + interval '9 minutes' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(due_ids(&db).await, [run.id]);

    // Started, it isn't due again.
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();
    assert!(due_ids(&db).await.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_a_run_that_did_something_and_ended_by_itself_gets_a_digest(db: PgPool) {
    // A run that stopped early, its last window spent.
    let run = run_ending_in(&db, Duration::hours(2)).await;
    let stop = |reason: &'static str, ago: i64| {
        let db = db.clone();
        async move {
            sqlx::query(
                "update autopilot_runs set stopped_at = now() - make_interval(mins => $3), stop_reason = $2 \
                 where id = $1",
            )
            .bind(run.id)
            .bind(reason)
            .bind(ago as i32)
            .execute(&db)
            .await
            .unwrap();
        }
    };
    stop("spent", 1).await;
    // Without sessions, there's nothing to write about.
    assert!(due_ids(&db).await.is_empty());
    adopt_session(&db, &run, "parked").await;
    assert_eq!(due_ids(&db).await, [run.id]);

    // Stopped by the owner: they're there.
    stop("stopped", 1).await;
    assert!(due_ids(&db).await.is_empty());
    // Long ago, as after the runtime was down.
    stop("done", 90).await;
    assert!(due_ids(&db).await.is_empty());
    stop("done", 1).await;
    assert_eq!(due_ids(&db).await, [run.id]);

    // Turned off in the settings.
    sqlx::query("update autopilot_settings set digest = false where graph_id = $1")
        .bind(run.graph_id)
        .execute(&db)
        .await
        .unwrap();
    assert!(due_ids(&db).await.is_empty());
    sqlx::query("update autopilot_settings set digest = true where graph_id = $1")
        .bind(run.graph_id)
        .execute(&db)
        .await
        .unwrap();

    // One that couldn't start isn't tried again.
    sqlx::query("update autopilot_runs set digest_error = 'no agent' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(due_ids(&db).await.is_empty());

    // Past its end, the account is the owner's again.
    let ended = run_ending_in(&db, Duration::minutes(-1)).await;
    adopt_session(&db, &ended, "parked").await;
    sqlx::query(
        "update autopilot_runs set stopped_at = now(), stop_reason = 'ended' where id = $1",
    )
    .bind(ended.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(due_ids(&db).await.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_the_digest_session_writes_the_digest_and_has_its_scope(db: PgPool) {
    let run = run_ending_in(&db, Duration::hours(1)).await;
    let worker = adopt_session(&db, &run, "parked").await;
    let writer = session(&db, "working").await;
    let other = session(&db, "working").await;
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(writer)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(digest::run_of(&db, writer).await.unwrap(), Some(run.id));
    assert_eq!(digest::run_of(&db, other).await.unwrap(), None);
    assert!(
        digest::write(&db, other, &json!({"text": "hi"}))
            .await
            .is_err()
    );
    assert!(
        digest::write(&db, writer, &json!({"text": "  "}))
            .await
            .is_err()
    );
    assert!(
        digest::write(&db, writer, &json!({"text": "x".repeat(20_001)}))
            .await
            .is_err()
    );
    digest::write(&db, writer, &json!({"text": "First"}))
        .await
        .unwrap();
    digest::write(
        &db,
        writer,
        &json!({"text": "## Morning\n\nMerge #1 first."}),
    )
    .await
    .unwrap();
    let run = run_by_id(&db, run.id).await;
    assert_eq!(run.digest.as_deref(), Some("## Morning\n\nMerge #1 first."));
    assert!(run.digest_at.is_some());

    // The run's view covers its sessions and the one writing its digest.
    let scope = digest::scope(&db, &run).await.unwrap();
    assert_eq!(scope.sessions, [worker, writer]);
}

async fn run_by_id(db: &PgPool, id: Uuid) -> Run {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where id = $1"
    )))
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[test]
fn the_digest_session_is_told_what_the_run_did_and_what_to_write() {
    let graph_id = Uuid::now_v7();
    let session = Uuid::now_v7();
    let item = Uuid::now_v7();
    let at = |h: u32| {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
            .and_utc()
    };
    let prompt = digest::prompt(&Report {
        run: Uuid::nil(),
        graph: "sloppod".into(),
        graph_id,
        started_at: at(22) - Duration::days(1),
        ends_at: at(7),
        stop_reason: Some("spent".into()),
        sessions: vec![Reported {
            id: session,
            title: "Fix the flaky test".into(),
            item: Some((item, "The flaky test".into())),
            phase: "parked".into(),
            wrapped_up: true,
            summary: Some("Found the race; PR open".into()),
            pulls: vec![
                "bo0tzz/sloppod#12 \"Fix it\" (OPEN) https://github.com/bo0tzz/sloppod/pull/12"
                    .into(),
            ],
            failure: Some("The turn failed: overloaded (2 times)".into()),
            ..Default::default()
        }],
        resets_held: 0,
        resets_expiring: Vec::new(),
    });
    for expected in [
        "graph `sloppod`",
        "from 2026-12-06 22:00 UTC until 07:00 UTC",
        "until its last window had no room for another session",
        "/?run=00000000-0000-0000-0000-000000000000",
        "Open it with a short overview of what the run landed",
        "grouped by what they do for the user rather than by session or pull request",
        "a session woken from an earlier run lists what it opened then too",
        "`gh pr view --json mergedAt,isDraft,mergeable,statusCheckRollup`",
        "Then say what a list can't",
        "conflict or overlap",
        "patterns across sessions",
        "order for the morning",
        "`propose_work_plan`",
        "`write_digest`",
        "`finish_session`",
        "its reset carries you on after then, still write the digest and finish",
        &format!("/work/{graph_id}?item=<id>"),
        &format!(
            "- [Fix the flaky test](/sessions/{session}), started for \"The flaky test\" ({item}); parked; handed its item back unfinished"
        ),
        "Its summary: Found the race; PR open",
        "Pull request: bo0tzz/sloppod#12 \"Fix it\" (OPEN)",
        "Failed: The turn failed: overloaded (2 times)",
    ] {
        assert!(prompt.contains(expected), "{expected:?} in:\n{prompt}");
    }
}

#[test]
fn the_digest_tool_is_offered_by_its_name() {
    assert_eq!(digest::tool()["name"], digest::WRITE);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_digest_session_is_held_once_its_run_is_past_its_end(db: PgPool) {
    let run = run_ending_in(&db, Duration::minutes(5)).await;
    adopt_session(&db, &run, "parked").await;
    let writer = session(&db, "working").await;
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(writer)
        .execute(&db)
        .await
        .unwrap();
    let held_to = |db: PgPool| async move {
        sqlx::query_scalar::<_, Option<Uuid>>("select autopilot_run from sessions where id = $1")
            .bind(writer)
            .fetch_one(&db)
            .await
            .unwrap()
    };

    // Before the end, it's left to write.
    assert!(digest::hold_past_end(&db).await.unwrap().is_empty());
    // A run that stopped early, before its end, too.
    sqlx::query(
        "update autopilot_runs set stopped_at = now(), stop_reason = 'spent' where id = $1",
    )
    .bind(run.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(digest::hold_past_end(&db).await.unwrap().is_empty());

    // Past the end, it's held to the run, as its sessions are: parked by the controller and woken only by the owner.
    sqlx::query("update autopilot_runs set ends_at = now() - interval '1 minute' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(digest::hold_past_end(&db).await.unwrap(), [writer]);
    assert_eq!(held_to(db.clone()).await, Some(run.id));
    assert!(held(&db, writer).await.unwrap());

    // Parked, the next run on the graph doesn't take it over.
    set_phase(&db, writer, "parked").await;
    let next = new_run_after(&db, &run).await;
    assert!(
        !matches!(pick(&db, &next).await.unwrap(), Pick::Wake { session, .. } if session == writer)
    );

    // The owner woke it: let go, it isn't held again.
    release_held(&db, writer).await.unwrap();
    assert!(digest::hold_past_end(&db).await.unwrap().is_empty());
    assert_eq!(held_to(db.clone()).await, None);
}

/// A run going on the same graph and account after `run`.
async fn new_run_after(db: &PgPool, run: &Run) -> Run {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at) \
         values ($1, $2, 'dev', $3, now() + interval '5 hours') returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(run.graph_id)
    .bind(run.account)
    .fetch_one(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_digest_the_usage_limit_stopped_is_not_held_and_carries_on_at_the_reset(db: PgPool) {
    let run = run_ending_in(&db, Duration::minutes(5)).await;
    let worker = adopt_session(&db, &run, "parked").await;
    let writer = session(&db, "working").await;
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(writer)
        .execute(&db)
        .await
        .unwrap();
    // Both stop at the account's usage limit, which resets after the run's end; only the digest's is recorded on it.
    let reset = chrono::SubsecRound::trunc_subsecs(Utc::now() + Duration::hours(2), 0);
    for id in [worker, writer] {
        digest::limited(&db, id, reset).await.unwrap();
        db::set_limited_until(&db, id, Some(reset)).await.unwrap();
    }

    // Past the run's end, the digest isn't held: it keeps its wait, which the reset (or a restart's restored wait)
    // carries on, and nothing parks it or drops its wait as a held session's.
    sqlx::query(
        "update autopilot_runs set stopped_at = now(), stop_reason = 'spent', \
           ends_at = now() - interval '1 minute' where id = $1",
    )
    .bind(run.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(digest::hold_past_end(&db).await.unwrap().is_empty());
    assert!(!held(&db, writer).await.unwrap());
    assert!(held(&db, worker).await.unwrap());
    let limited = db::limited_sessions(&db).await.unwrap();
    assert!(limited.contains(&(writer, reset)), "{limited:?}");
    // Nor later.
    assert!(digest::hold_past_end(&db).await.unwrap().is_empty());

    // Carried on after the run's end, it writes the digest.
    digest::write(&db, writer, &json!({"text": "Merge #12 first."}))
        .await
        .unwrap();
    assert_eq!(
        run_by_id(&db, run.id).await.digest.as_deref(),
        Some("Merge #12 first.")
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_digest_the_reset_carried_on_before_its_run_s_end_is_held_at_the_end(db: PgPool) {
    let run = run_ending_in(&db, Duration::minutes(5)).await;
    adopt_session(&db, &run, "parked").await;
    let writer = session(&db, "working").await;
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(writer)
        .execute(&db)
        .await
        .unwrap();
    // Its wait ended before the run's end, and it's still at it when the end comes: held, as any digest is.
    digest::limited(&db, writer, Utc::now() - Duration::minutes(10))
        .await
        .unwrap();
    sqlx::query(
        "update autopilot_runs set stopped_at = now(), stop_reason = 'spent', \
           ends_at = now() - interval '1 minute' where id = $1",
    )
    .bind(run.id)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(digest::hold_past_end(&db).await.unwrap(), [writer]);
    assert!(held(&db, writer).await.unwrap());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_digest_whose_wait_moved_before_its_run_s_end_is_held_at_the_end(db: PgPool) {
    let run = run_ending_in(&db, Duration::minutes(5)).await;
    adopt_session(&db, &run, "parked").await;
    let writer = session(&db, "working").await;
    sqlx::query("update autopilot_runs set digest_session = $2 where id = $1")
        .bind(run.id)
        .bind(writer)
        .execute(&db)
        .await
        .unwrap();
    // It stops at the usage limit until after the run's end, then the account recovers early: a quota update moves its
    // wait to before the end, and the reset carries it on then.
    let reset = Utc::now() + Duration::hours(2);
    digest::limited(&db, writer, reset).await.unwrap();
    db::set_limited_until(&db, writer, Some(reset))
        .await
        .unwrap();
    db::set_limited_until(&db, writer, Some(Utc::now() - Duration::minutes(10)))
        .await
        .unwrap();
    db::set_limited_until(&db, writer, None).await.unwrap();

    // Still at it when the end comes: held, as any digest the reset carried on before the end.
    sqlx::query(
        "update autopilot_runs set stopped_at = now(), stop_reason = 'spent', \
           ends_at = now() - interval '1 minute' where id = $1",
    )
    .bind(run.id)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(digest::hold_past_end(&db).await.unwrap(), [writer]);
    assert!(held(&db, writer).await.unwrap());
}

#[test]
fn the_digest_says_when_the_run_ended_with_resets_held_and_when_they_expire() {
    let at = |d: u32, h: u32| {
        chrono::NaiveDate::from_ymd_opt(2026, 12, d)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
            .and_utc()
    };
    let report = |resets_held, resets_expiring| Report {
        run: Uuid::nil(),
        graph: "sloppod".into(),
        graph_id: Uuid::nil(),
        started_at: at(6, 22),
        ends_at: at(7, 7),
        stop_reason: None,
        sessions: Vec::new(),
        resets_held,
        resets_expiring,
    };
    let none = digest::prompt(&report(0, Vec::new()));
    assert!(!none.contains("reset is room"), "{none}");
    let held = digest::prompt(&report(3, vec![(at(8, 14), 1), (at(9, 2), 2)]));
    for expected in [
        "still holding 3 resets of its usage limits, expiring at 2026-12-08 14:00 UTC, 2026-12-09 02:00 UTC (2 of them)",
        "Autopilot never uses one: only the user does",
        "Say in the digest that the run ended with resets held and when they expire",
    ] {
        assert!(held.contains(expected), "{expected:?} in:\n{held}");
    }
    let unlisted = digest::prompt(&report(1, Vec::new()));
    assert!(
        unlisted.contains("still holding a reset of its usage limits; when it expires isn't known"),
        "{unlisted}"
    );
}
