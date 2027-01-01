use chrono::{Duration as Span, TimeZone};
use sloppod_contracts::Grant;
use sloppod_protocol::api::Phase;

use super::*;

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn reads_until_as_a_time_or_a_duration() {
    let now = Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
    assert_eq!(parse_until("30m", now).unwrap(), now + Span::minutes(30));
    assert_eq!(parse_until("2h", now).unwrap(), now + Span::hours(2));
    assert_eq!(parse_until("3d", now).unwrap(), now + Span::days(3));
    assert_eq!(parse_until("1w", now).unwrap(), now + Span::weeks(1));
    assert_eq!(parse_until("4 hours", now).unwrap(), now + Span::hours(4));
    assert_eq!(parse_until("45s", now).unwrap(), now + Span::seconds(45));
    assert_eq!(
        parse_until("2026-12-09T09:00:00+01:00", now).unwrap(),
        at("2026-12-09T08:00:00Z")
    );
    for wrong in ["soon", "2", "h", "2y", "-2h", "99999999999999d"] {
        assert!(parse_until(wrong, now).is_err(), "{wrong}");
    }
}

#[test]
fn a_timer_is_between_the_deployments_limits() {
    let limits = Limits {
        min: Span::minutes(10),
        default: Span::days(7),
        max: Span::days(30),
    };
    let now = Utc::now();
    assert!(limits.check(now + Span::minutes(9), now).is_err());
    assert!(limits.check(now + Span::minutes(10), now).is_ok());
    assert!(limits.check(now + Span::days(30), now).is_ok());
    let far = limits.check(now + Span::days(31), now).unwrap_err();
    assert!(far.contains("30 days"), "{far}");
    assert_eq!(period(Span::minutes(10)), "10 minutes");
    assert_eq!(period(Span::hours(1)), "1 hour");
    assert_eq!(period(Span::seconds(30)), "30 seconds");
    assert_eq!(period(Span::seconds(90)), "90 seconds");
    assert_eq!(period(Span::seconds(3601)), "3601 seconds");
    assert_eq!(period(Span::seconds(86_401)), "86401 seconds");
    assert_eq!(period(Span::days(7)), "7 days");
}

#[test]
fn events_need_a_filter_that_compiles() {
    let events = parse_events(&json!([
        {"event": "pull_request", "repo": " o/r ", "filter": " payload.action == 'closed' "},
        {"event": "release", "repo": "o/lib", "filter": ""},
    ]))
    .unwrap();
    assert_eq!(events[0].repo, "o/r");
    assert_eq!(
        events[0].filter.as_deref(),
        Some("payload.action == 'closed'")
    );
    assert_eq!(events[1].filter, None);
    let wrong = parse_events(
        &json!([{"event": "pull_request", "repo": "o/r", "filter": "payload.action =="}]),
    )
    .unwrap_err();
    assert!(wrong.contains("isn't CEL that compiles"), "{wrong}");
    assert!(parse_events(&json!([{"event": "pull_request"}])).is_err());
    assert!(parse_events(&json!("pull_request")).is_err());
    assert!(parse_events(&Value::Null).unwrap().is_empty());
    let many: Vec<Value> = (0..=EVENTS_LIMIT)
        .map(|_| json!({"event": "push", "repo": "o/r"}))
        .collect();
    assert!(parse_events(&Value::Array(many)).is_err());
}

#[test]
fn filters_read_the_payload() {
    let payload = cel::to_value(json!({
        "action": "closed",
        "pull_request": {"number": 42, "merged": true, "labels": [{"name": "deps"}]},
        "sender": {"login": "renovate[bot]"},
    }))
    .unwrap();
    let holds = |filter: &str| holds(filter, "pull_request", &payload);
    assert!(holds(
        "payload.action == 'closed' && payload.pull_request.number == 42 && payload.pull_request.merged"
    ));
    assert!(holds("payload.sender.login == 'renovate[bot]'"));
    assert!(holds(
        "payload.pull_request.labels.exists(l, l.name == 'deps')"
    ));
    assert!(holds("event == 'pull_request'"));
    assert!(!holds("payload.action == 'opened'"));
    assert!(
        !holds("payload.workflow_run.name == 'deploy'"),
        "a field it lacks"
    );
    assert!(holds("!has(payload.workflow_run)"));
    assert!(!holds("payload.action"), "not a boolean");
    assert!(!holds("payload.action =="), "doesn't compile");
}

#[test]
fn a_payload_is_trimmed_to_what_says_something() {
    let payload = json!({
        "action": "published",
        "release": {
            "tag_name": "v1.2.0",
            "html_url": "https://github.com/o/lib/releases/tag/v1.2.0",
            "assets_url": "https://api.github.com/repos/o/lib/releases/1/assets",
            "node_id": "RE_1",
            "author": {"login": "ada", "id": 7, "node_id": "U_1", "avatar_url": "https://avatars"},
            "body": "x".repeat(10_000),
        },
        "repository": {"full_name": "o/lib", "html_url": "https://github.com/o/lib", "private": false},
        "sender": {"login": "ada", "id": 7, "node_id": "U_1"},
        "installation": {"id": 1},
    });
    let text = trimmed(&payload);
    assert!(text.contains("\"tag_name\": \"v1.2.0\""), "{text}");
    assert!(text.contains("\"author\": \"ada\""), "{text}");
    assert!(text.contains("\"repository\": \"o/lib\""), "{text}");
    assert!(
        !text.contains("assets_url") && !text.contains("node_id") && !text.contains("installation")
    );
    assert!(
        text.contains(&format!("\"{}…\"", "x".repeat(TEXT_LIMIT))),
        "a long text is cut"
    );
    assert!(!text.ends_with("… (trimmed)"));
    let many: Vec<Value> = (0..300)
        .map(|n| json!({"name": format!("label {n}")}))
        .collect();
    let long = trimmed(&json!({"labels": many}));
    assert!(long.ends_with("… (trimmed)"));
    assert!(long.chars().count() < PAYLOAD_LIMIT + 20);
    assert_eq!(
        object_url("release", &payload),
        Some("https://github.com/o/lib/releases/tag/v1.2.0")
    );
    let comment = json!({
        "issue": {"html_url": "https://github.com/o/r/issues/7"},
        "comment": {"html_url": "https://github.com/o/r/issues/7#issuecomment-1"},
    });
    assert_eq!(
        object_url("issue_comment", &comment),
        Some("https://github.com/o/r/issues/7#issuecomment-1")
    );
}

async fn session_on(db: &PgPool, owner: &str, repo: &str) -> Uuid {
    let id = sloppod_db::test_util::session(db, owner).await;
    db::add_grant(
        db,
        id,
        &Grant::new("repo", json!({"repo": repo, "access": "ro"})),
    )
    .await
    .unwrap();
    id
}

fn event(event: &str, repo: &str, filter: Option<&str>) -> WaitEvent {
    WaitEvent {
        event: event.into(),
        repo: repo.into(),
        filter: filter.map(str::to_owned),
    }
}

fn delivery(owners: &[&str], kind: &str, payload: Value) -> Delivery {
    Delivery {
        owners: owners.iter().map(|o| (*o).to_owned()).collect(),
        kind: kind.into(),
        repo: payload["repository"]["full_name"]
            .as_str()
            .map(str::to_owned),
        payload,
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_delivery_ends_the_waits_it_matches(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let week = Utc::now() + Span::days(7);
    let merged = waits::insert(
        &db,
        s,
        "PR 42 to merge",
        week,
        &[event(
            "pull_request",
            "o/r",
            Some("payload.action == 'closed' && payload.pull_request.number == 42 && payload.pull_request.merged"),
        )],
        None, None
    )
    .await
    .unwrap();
    let other = waits::insert(
        &db,
        s,
        "PR 43 to merge",
        week,
        &[event(
            "pull_request",
            "o/r",
            Some("payload.pull_request.number == 43"),
        )],
        None,
        None,
    )
    .await
    .unwrap();
    let elsewhere = session_on(&db, "someone-else", "o/r").await;
    let theirs = waits::insert(
        &db,
        elsewhere,
        "theirs",
        week,
        &[event("pull_request", "o/r", None)],
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        db::get_session(&db, s)
            .await
            .unwrap()
            .unwrap()
            .to_api()
            .waits,
        2
    );

    let payload = json!({
        "action": "closed",
        "repository": {"full_name": "O/R"},
        "pull_request": {"number": 42, "merged": true, "html_url": "https://github.com/o/r/pull/42"},
    });
    // Another event, another repository, or a filter that doesn't hold end nothing.
    assert!(
        end_delivered(&db, &delivery(&["dev"], "issues", payload.clone()))
            .await
            .is_empty()
    );
    let mut on_other = payload.clone();
    on_other["repository"]["full_name"] = json!("o/other");
    assert!(
        end_delivered(&db, &delivery(&["dev"], "pull_request", on_other))
            .await
            .is_empty()
    );
    let mut opened = payload.clone();
    opened["action"] = json!("opened");
    assert!(
        end_delivered(&db, &delivery(&["dev"], "pull_request", opened))
            .await
            .is_empty()
    );

    let ended = end_delivered(&db, &delivery(&["dev"], "pull_request", payload.clone())).await;
    assert_eq!(
        ended.len(),
        1,
        "only the owner's App's delivery, and only the wait it matches"
    );
    let wait = &ended[0];
    let notice = wait.notice.as_deref().unwrap();
    assert_eq!(wait.id, merged.id);
    assert_eq!(wait.ended_how.as_deref(), Some("event"));
    assert_eq!(wait.fired.as_ref().unwrap()["action"], "closed");
    assert!(
        notice.contains(&merged.id.to_string()) && notice.contains("PR 42 to merge"),
        "{notice}"
    );
    assert!(
        notice.contains("https://github.com/o/r/pull/42"),
        "{notice}"
    );
    assert!(notice.contains("action `closed`"), "{notice}");
    // Once only.
    assert!(
        end_delivered(&db, &delivery(&["dev"], "pull_request", payload.clone()))
            .await
            .is_empty()
    );
    let open: Vec<Uuid> = waits::open(&db, s)
        .await
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(open, [other.id]);

    // The other owner's wait ends at their App's delivery, while their session holds a grant for the repository.
    sqlx::query("delete from session_grants where session_id = $1")
        .bind(elsewhere)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        end_delivered(
            &db,
            &delivery(&["someone-else"], "pull_request", payload.clone())
        )
        .await
        .is_empty()
    );
    session_grant(&db, elsewhere, "o/r").await;
    let ended = end_delivered(&db, &delivery(&["someone-else"], "pull_request", payload)).await;
    assert_eq!(ended[0].id, theirs.id);
}

async fn session_grant(db: &PgPool, session: Uuid, repo: &str) {
    db::add_grant(
        db,
        session,
        &Grant::new("repo", json!({"repo": repo, "access": "ro"})),
    )
    .await
    .unwrap();
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_timer_fires_once_and_a_stopped_wait_not_at_all(db: PgPool) {
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let soon = Utc::now() + Span::minutes(10);
    let timer = waits::insert(
        &db,
        s,
        "the deploy to settle",
        soon,
        &[event("release", "o/r", None)],
        None,
        None,
    )
    .await
    .unwrap();
    let stopped = waits::insert(&db, s, "something else", soon, &[], None, None)
        .await
        .unwrap();
    assert!(end_due(&db, Utc::now()).await.is_empty(), "not yet");
    assert!(
        waits::end(&db, s, stopped.id, "stopped", None, None)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        waits::end(&db, Uuid::now_v7(), timer.id, "stopped", None, None)
            .await
            .unwrap()
            .is_none(),
        "only its own session's"
    );

    let later = Utc::now() + Span::minutes(11);
    let ended = end_due(&db, later).await;
    assert_eq!(ended.len(), 1);
    let wait = &ended[0];
    let notice = wait.notice.as_deref().unwrap();
    assert_eq!(
        (wait.id, wait.ended_how.as_deref()),
        (timer.id, Some("time"))
    );
    assert!(
        notice.contains("its timer ran out") && notice.contains("before `release` on o/r"),
        "{notice}"
    );
    assert!(end_due(&db, later).await.is_empty());
    assert!(waits::open(&db, s).await.unwrap().is_empty());

    // Its notice is kept with it until the session's queue has it, so a restart before that tells it then: whichever
    // replica claims it.
    let replica = Uuid::now_v7();
    sloppod_db::replicas::register(&db, replica, None)
        .await
        .unwrap();
    assert!(
        waits::claim_untold(&db, Utc::now() - Span::minutes(1), replica)
            .await
            .unwrap()
            .is_empty(),
        "left to the path that fired it for a while"
    );
    let claimed = waits::claim_untold(&db, Utc::now(), replica).await.unwrap();
    assert_eq!(
        claimed
            .iter()
            .map(|w| (w.id, w.notice.as_deref(), w.claim))
            .collect::<Vec<_>>(),
        [(timer.id, Some(notice), 1)]
    );
    let other = Uuid::now_v7();
    sloppod_db::replicas::register(&db, other, None)
        .await
        .unwrap();
    assert!(
        waits::claim_untold(&db, Utc::now(), other)
            .await
            .unwrap()
            .is_empty(),
        "not while a live replica holds it"
    );
    assert!(waits::told(&db, timer.id, 1).await.unwrap());
    assert!(
        !waits::told(&db, timer.id, 1).await.unwrap(),
        "counted once"
    );
    assert!(
        waits::claim_untold(&db, Utc::now(), replica)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !waits::told(&db, stopped.id, 0).await.unwrap(),
        "a stopped wait tells nothing"
    );
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.condition_wakes, 1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_waiting_session_parks_once_quiet_and_neither_settles_nor_archives(db: PgPool) {
    let to_park = |db: PgPool| async move {
        waits::to_park(&db, Utc::now() + Span::minutes(1))
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    let s = sloppod_db::test_util::session(&db, "dev").await;
    db::set_phase(&db, s, Phase::Idle).await.unwrap();
    db::set_finished(&db, s, Some("done")).await.unwrap();
    let settles = |db: PgPool| async move {
        db::settled_after_pulls(
            &db,
            Utc::now() + Span::minutes(1),
            Utc::now() + Span::minutes(1),
        )
        .await
        .unwrap()
        .iter()
        .any(|row| row.id == s)
    };
    assert!(settles(db.clone()).await);

    let wait = waits::insert(
        &db,
        s,
        "a release",
        Utc::now() + Span::days(1),
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    assert!(to_park(db.clone()).await.is_empty(), "not set to park");
    waits::set_parks(&db, s, true).await.unwrap();
    assert_eq!(to_park(db.clone()).await, [s]);
    assert!(
        waits::to_park(&db, Utc::now() - Span::minutes(1))
            .await
            .unwrap()
            .is_empty(),
        "not quiet for long enough"
    );
    assert!(!settles(db.clone()).await, "a session waiting isn't done");

    // A question for the user doesn't keep it up, but the user writing to it does.
    waits::set_parks(&db, s, false).await.unwrap();
    assert!(to_park(db.clone()).await.is_empty());
    waits::set_parks(&db, s, true).await.unwrap();

    // Parked, it isn't archived while it waits, and its quiet counts from when its last wait ended.
    db::set_phase(&db, s, Phase::Parked).await.unwrap();
    db::set_checkouts(&db, s, &[], true, true, Utc::now())
        .await
        .unwrap();
    let archivable = |db: PgPool| async move {
        db::due_for_archive(&db, Some(Utc::now() + Span::minutes(1)), None)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == s)
    };
    assert!(!archivable(db.clone()).await, "waiting");
    waits::end(&db, s, wait.id, "stopped", None, None)
        .await
        .unwrap();
    assert!(archivable(db.clone()).await);
    assert!(
        !db::due_for_archive(&db, Some(Utc::now() - Span::seconds(30)), None)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == s),
        "quiet only since its wait ended"
    );
    assert!(
        to_park(db.clone()).await.is_empty(),
        "parked, and no wait open"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_checks_runs_are_taken_when_due_and_kept(db: PgPool) {
    use sloppod_protocol::api::WaitCheckRun;
    let s = session_on(&db, "dev", "o/r").await;
    let run = |n: usize, error: Option<&str>| WaitCheckRun {
        at: (Utc::now() + Span::seconds(n as i64)).to_rfc3339(),
        wake: false,
        note: Some(format!("run {n}")),
        error: error.map(str::to_owned),
    };
    let config = json!({"repo": "o/r"});
    let wait = waits::insert(
        &db,
        s,
        "a release",
        Utc::now() + Span::days(1),
        &[],
        Some(&waits::NewCheck {
            module: b"\0asm module",
            every_secs: 900,
            config: &config,
            next_at: Utc::now() - Span::minutes(1),
            first_run: &run(0, Some("it took longer than 10s")),
        }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(wait.check_failures, 1);
    assert_eq!(
        waits::module(&db, wait.id).await.unwrap().unwrap(),
        b"\0asm module"
    );
    let api = wait.to_api().check.unwrap();
    assert_eq!(
        (api.every_secs, api.config, api.runs.len()),
        (900, config, 1)
    );

    let now = Utc::now();
    let taken = waits::take_due_checks(&db, now, 10).await.unwrap();
    assert_eq!(taken.iter().map(|w| w.id).collect::<Vec<_>>(), [wait.id]);
    let next = taken[0].check_next_at.unwrap();
    assert!(
        next >= now + Span::seconds(900) && next <= now + Span::seconds(990),
        "{next}"
    );
    assert!(
        waits::take_due_checks(&db, now, 10)
            .await
            .unwrap()
            .is_empty(),
        "taken once"
    );

    let failed = waits::record_check(&db, wait.id, &run(1, Some("boom")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.check_failures, 2);
    let fine = waits::record_check(&db, wait.id, &run(2, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fine.check_failures, 0,
        "a run that doesn't fail resets the count"
    );
    let mut last = fine;
    for n in 3..15 {
        last = waits::record_check(&db, wait.id, &run(n, None))
            .await
            .unwrap()
            .unwrap();
    }
    let runs = last.check_runs();
    assert_eq!(runs.len(), 10);
    assert_eq!(runs[0].note.as_deref(), Some("run 14"), "the latest first");
    assert_eq!(runs[9].note.as_deref(), Some("run 5"));

    waits::end(&db, s, wait.id, "stopped", None, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        waits::record_check(&db, wait.id, &run(15, None))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        waits::take_due_checks(&db, Utc::now() + Span::days(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A wait whose timer has run out, ended with its notice, for its session `s`.
async fn fired_wait(db: &PgPool, s: Uuid) -> WaitRow {
    let wait = waits::insert(
        db,
        s,
        "the deploy",
        Utc::now() + Span::minutes(10),
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    let ended = end_due(db, Utc::now() + Span::minutes(11)).await;
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].id, wait.id);
    ended.into_iter().next().unwrap()
}

/// A replica registered as alive.
async fn replica(db: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sloppod_db::replicas::register(db, id, None).await.unwrap();
    id
}

/// A replica's heartbeat stops long enough that it counts as dead, as one paused or gone does.
async fn lapse(db: &PgPool, replica: Uuid) {
    sqlx::query(
        "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
    )
    .bind(replica)
    .execute(db)
    .await
    .unwrap();
}

/// How many copies of `notice` session `s` has: in its kept queue, and in its log.
async fn copies(db: &PgPool, s: Uuid, notice: &str) -> (usize, usize) {
    let queued = db::queues(db)
        .await
        .unwrap()
        .into_iter()
        .filter(|(id, _)| *id == s)
        .flat_map(|(_, messages)| messages)
        .filter(|m| m["blocks"][0]["text"].as_str() == Some(notice))
        .count();
    let logged = db::events_before(db, s, i64::MAX, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, _, p)| {
            p["_meta"]["sloppod"]["notice"] == true && p["content"]["text"].as_str() == Some(notice)
        })
        .count();
    (queued, logged)
}

async fn receipts(db: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from notice_receipts")
        .fetch_one(db)
        .await
        .unwrap()
}

fn hub(db: &PgPool) -> Arc<crate::session::Hub> {
    Arc::new(crate::session::Hub::new(Arc::new(crate::store::PgStore(
        db.clone(),
    ))))
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_notice_two_workers_send_at_once_lands_once(db: PgPool) {
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let wait = fired_wait(&db, s).await;
    let notice = wait.notice.clone().unwrap();
    let a = replica(&db).await;
    let claimed = waits::claim_notice(&db, wait.id, a).await.unwrap().unwrap();
    assert_eq!(claimed.claim, 1);
    let receipt = Receipt::wait(wait.id, claimed.claim);

    // Two workers sending under the same claim at once, through the hub holding the session (until sessions have
    // owners, ADR 38 step 4, the runtime is one replica), with news already queued for it.
    let one = hub(&db);
    assert!(one.notify(s, "sloppod: earlier news".into()).await);
    let (x, y) = tokio::join!(
        one.notify_once(s, notice.clone(), &receipt),
        one.notify_once(s, notice.clone(), &receipt)
    );
    assert!(x && y, "a dropped copy counts as told");
    assert_eq!(copies(&db, s, &notice).await, (1, 1));
    assert_eq!(receipts(&db).await, 1);
    assert_eq!(
        copies(&db, s, "sloppod: earlier news").await,
        (1, 1),
        "what was queued stays"
    );

    assert!(waits::told(&db, wait.id, claimed.claim).await.unwrap());
    assert_eq!(
        receipts(&db).await,
        0,
        "the receipt goes with the wait told"
    );
    assert!(one.notify_once(s, notice.clone(), &receipt).await);
    assert_eq!(copies(&db, s, &notice).await, (1, 1), "nor after it's told");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_notice_sent_again_after_its_worker_died_lands_once(db: PgPool) {
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let wait = fired_wait(&db, s).await;
    let notice = wait.notice.clone().unwrap();
    let (a, b) = (replica(&db).await, replica(&db).await);
    let first = waits::claim_notice(&db, wait.id, a).await.unwrap().unwrap();
    assert!(
        waits::claim_notice(&db, wait.id, b)
            .await
            .unwrap()
            .is_none(),
        "not while a holds it"
    );
    assert!(
        hub(&db)
            .notify_once(s, notice.clone(), &Receipt::wait(wait.id, first.claim))
            .await
    );

    // a dies before marking it told; b claims it, and sends it again.
    lapse(&db, a).await;
    let second = waits::claim_untold(&db, Utc::now(), b).await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].claim, 2);
    let hub_b = hub(&db);
    assert!(
        hub_b
            .notify_once(s, notice.clone(), &Receipt::wait(wait.id, 2))
            .await
    );
    assert_eq!(
        copies(&db, s, &notice).await,
        (1, 1),
        "the receipt drops it"
    );
    assert!(
        !waits::told(&db, wait.id, first.claim).await.unwrap(),
        "not under the lapsed claim"
    );
    assert!(waits::told(&db, wait.id, 2).await.unwrap());
    let row = db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.condition_wakes, 1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_stale_paused_worker_sends_nothing(db: PgPool) {
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let wait = fired_wait(&db, s).await;
    let notice = wait.notice.clone().unwrap();
    let (a, b) = (replica(&db).await, replica(&db).await);
    let stale = waits::claim_notice(&db, wait.id, a).await.unwrap().unwrap();

    // a pauses past its claim before sending; b takes the notice over.
    lapse(&db, a).await;
    let current = waits::claim_notice(&db, wait.id, b).await.unwrap().unwrap();
    assert_eq!(current.claim, stale.claim + 1);

    // a carries on: its copy is dropped, before b's or after b's is told.
    let hub_a = hub(&db);
    assert!(
        hub_a
            .notify_once(s, notice.clone(), &Receipt::wait(wait.id, stale.claim))
            .await
    );
    assert_eq!(copies(&db, s, &notice).await, (0, 0));
    assert_eq!(receipts(&db).await, 0);
    assert!(
        hub(&db)
            .notify_once(s, notice.clone(), &Receipt::wait(wait.id, current.claim))
            .await
    );
    assert_eq!(copies(&db, s, &notice).await, (1, 1));
    assert!(waits::told(&db, wait.id, current.claim).await.unwrap());
    assert!(
        hub_a
            .notify_once(s, notice.clone(), &Receipt::wait(wait.id, stale.claim))
            .await
    );
    assert!(!waits::told(&db, wait.id, stale.claim).await.unwrap());
    assert_eq!(copies(&db, s, &notice).await, (1, 1));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_notice_kept_by_a_sender_that_stopped_before_logging_it_is_logged_once(db: PgPool) {
    use sloppod_db::notices::{self, Saved};

    let s = sloppod_db::test_util::session(&db, "dev").await;
    let wait = fired_wait(&db, s).await;
    let notice = wait.notice.clone().unwrap();
    let (a, b) = (replica(&db).await, replica(&db).await);
    let first = waits::claim_notice(&db, wait.id, a).await.unwrap().unwrap();

    // a's sender keeps the queue with the notice and its receipt, and stops before recording it in the log.
    let queue = [json!({"blocks": [{"type": "text", "text": notice}], "notice": true})];
    assert_eq!(
        notices::save_queue_once(&db, s, &queue, &Receipt::wait(wait.id, first.claim), None)
            .await
            .unwrap()
            .written()
            .unwrap(),
        Saved::Kept
    );
    assert_eq!(copies(&db, s, &notice).await, (1, 0));

    // b takes it over: the queue has it, so only the log gets it, once.
    lapse(&db, a).await;
    let second = waits::claim_notice(&db, wait.id, b).await.unwrap().unwrap();
    let hub_b = hub(&db);
    let receipt = Receipt::wait(wait.id, second.claim);
    assert!(hub_b.notify_once(s, notice.clone(), &receipt).await);
    assert_eq!(copies(&db, s, &notice).await, (1, 1));
    assert!(hub_b.notify_once(s, notice.clone(), &receipt).await);
    assert_eq!(copies(&db, s, &notice).await, (1, 1), "logged once");
    assert!(waits::told(&db, wait.id, second.claim).await.unwrap());
}

#[test]
fn deployed_is_a_commit() {
    assert_eq!(parse_deployed(&Value::Null).unwrap(), None);
    assert_eq!(
        parse_deployed(&json!({"contains": " E7FED13 "})).unwrap(),
        Some("e7fed13".into())
    );
    let full = "e7fed13dbb226bce8821dce04ff68cbc0f4492ce";
    assert_eq!(
        parse_deployed(&json!({"contains": full}))
            .unwrap()
            .as_deref(),
        Some(full)
    );
    for wrong in [
        json!({"contains": "e7fed1"}),
        json!({"contains": "main"}),
        json!({"contains": format!("{full}0")}),
        json!({"commit": "e7fed13"}),
        json!("e7fed13"),
    ] {
        assert!(parse_deployed(&wrong).is_err(), "{wrong}");
    }
}

/// sloppod's history on the fake GitHub: `aaaaaaa` ← `bbbbbbb` ← `ccccccc`, the fix being `bbbbbbb`.
async fn history() -> GitHubApp {
    let (fake, app) = crate::github::tests::fake_github().await;
    fake.add_commits(&[
        ("aaaaaaa", &[]),
        ("bbbbbbb", &["aaaaaaa"]),
        ("ccccccc", &["bbbbbbb"]),
    ]);
    app
}

#[tokio::test]
async fn a_build_has_a_commit_once_it_descends_from_it() {
    let app = history().await;
    // Already deployed: `wait_for` sets no wait.
    assert!(
        has_commit(&app, "o/sloppod", "ccccccc", "bbbbbbb")
            .await
            .unwrap()
    );
    assert!(
        has_commit(&app, "o/sloppod", "bbbbbbb", "bbbbbbb")
            .await
            .unwrap()
    );
    // Not yet: it sets one.
    assert!(
        !has_commit(&app, "o/sloppod", "aaaaaaa", "bbbbbbb")
            .await
            .unwrap()
    );
    let unknown = has_commit(&app, "o/sloppod", "ccccccc", "ddddddd")
        .await
        .unwrap_err();
    assert!(unknown.contains("knows no commit ddddddd"), "{unknown}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wait_for_a_deploy_fires_once_a_build_with_the_commit_runs(db: PgPool) {
    let app = history().await;
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let fix = waits::insert(
        &db,
        s,
        "the fix to be live",
        Utc::now() + Span::days(1),
        &[],
        None,
        Some("bbbbbbb"),
    )
    .await
    .unwrap();
    assert_eq!(fix.to_api().deployed.as_deref(), Some("bbbbbbb"));
    let other = waits::insert(
        &db,
        s,
        "something else",
        Utc::now() + Span::days(1),
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let has = |build: &'static str| {
        let (app, asked) = (&app, &asked);
        move |_owner: String, commit: String| async move {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            app.descends_from_public("o/sloppod", &commit, build).await
        }
    };

    // Not yet: the runtime runs a build from before the fix, and asks about the wait once.
    let mut checked = HashSet::new();
    assert!(
        end_deployed(
            &db,
            &hub(&db),
            Uuid::now_v7(),
            "aaaaaaa",
            &mut checked,
            has("aaaaaaa"),
            |_| async {}
        )
        .await
        .is_empty()
    );
    assert!(
        end_deployed(
            &db,
            &hub(&db),
            Uuid::now_v7(),
            "aaaaaaa",
            &mut checked,
            has("aaaaaaa"),
            |_| async {}
        )
        .await
        .is_empty()
    );
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(waits::open(&db, s).await.unwrap().len(), 2);

    // A deploy restarts the runtime on a build with the fix: the wait fires, and only it.
    // Asking fails at first (GitHub or the owner's App unreachable): it's asked again next time.
    let mut checked = HashSet::new();
    let failing = |_owner: String, _commit: String| async { anyhow::bail!("unreachable") };
    assert!(
        end_deployed(
            &db,
            &hub(&db),
            Uuid::now_v7(),
            "ccccccc",
            &mut checked,
            failing,
            |_| async {}
        )
        .await
        .is_empty()
    );
    // A draining replica ends none, leaving them to another (ADR 38).
    let draining = Uuid::now_v7();
    assert!(sloppod_db::claims::stop(draining, std::time::Duration::from_secs(1)).await);
    assert!(
        end_deployed(
            &db,
            &hub(&db),
            draining,
            "ccccccc",
            &mut HashSet::new(),
            has("ccccccc"),
            |_| async {}
        )
        .await
        .is_empty()
    );
    let told = std::sync::Mutex::new(Vec::new());
    let ended = end_deployed(
        &db,
        &hub(&db),
        Uuid::now_v7(),
        "ccccccc",
        &mut checked,
        has("ccccccc"),
        |wait: WaitRow| {
            told.lock().unwrap().push(wait.id);
            async {}
        },
    )
    .await;
    assert_eq!(ended.len(), 1);
    let wait = &ended[0];
    assert_eq!(*told.lock().unwrap(), [fix.id], "told as it ended");
    assert_eq!(
        (wait.id, wait.ended_how.as_deref()),
        (fix.id, Some("deployed"))
    );
    let notice = wait.notice.as_deref().unwrap();
    assert!(
        notice.contains("the fix to be live")
            && notice.contains("on build ccccccc, which has bbbbbbb in its history")
            && notice.contains("`.sloppod/runtime.json` names ccccccc"),
        "{notice}"
    );
    assert!(
        end_deployed(
            &db,
            &hub(&db),
            Uuid::now_v7(),
            "ccccccc",
            &mut HashSet::new(),
            has("ccccccc"),
            |_| async {}
        )
        .await
        .is_empty(),
        "once only"
    );
    let open: Vec<Uuid> = waits::open(&db, s)
        .await
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(open, [other.id]);
}

/// A wait ended by a tick under way as the replica starts to stop (ADR 38), for a session no replica owns, is told
/// before the hub drains: a draining hub claims no session, so it couldn't queue the notice.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wait_ended_as_the_replica_starts_to_stop_is_told_before_the_hub_drains(db: PgPool) {
    let s = sloppod_db::test_util::session(&db, "dev").await;
    sqlx::query("update sessions set phase = 'parked' where id = $1")
        .bind(s)
        .execute(&db)
        .await
        .unwrap();
    waits::insert(
        &db,
        s,
        "the deploy",
        Utc::now() + Span::minutes(10),
        &[],
        None,
        None,
    )
    .await
    .unwrap();
    let ip = |n: u8| Some(std::net::IpAddr::from([10, 0, 0, n]));
    let (replica, other) = (Uuid::now_v7(), Uuid::now_v7());
    for (id, n) in [(replica, 1), (other, 2)] {
        sloppod_db::replicas::register(&db, id, ip(n))
            .await
            .unwrap();
        sloppod_db::replicas::accept_links(&db, id).await.unwrap();
    }
    let hub = hub(&db);
    hub.set_replica(replica);
    // Another replica, draining, is handing off a session of its own.
    let theirs = sloppod_db::test_util::session(&db, "dev").await;
    let epoch = sloppod_db::owners::claim(&db, theirs, other)
        .await
        .unwrap()
        .unwrap();
    let fence = sloppod_db::owners::Fence {
        replica: other,
        epoch,
    };

    // A tick is under way as the replica is told to stop.
    let tick = ending(&hub, replica).expect("not stopping yet");
    let draining = tokio::spawn({
        let hub = hub.clone();
        let db = db.clone();
        async move { crate::replicas::start_draining(&hub, &db, replica).await }
    });
    while !hub.stopping() {
        tokio::task::yield_now().await;
    }
    // The others hand it nothing from now on, though it isn't draining yet.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while sloppod_db::owners::fewest_owned(&db, other)
            .await
            .unwrap()
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("still a target");
    assert_eq!(
        sloppod_db::owners::hand_off(&db, theirs, fence, replica)
            .await
            .unwrap(),
        None
    );
    assert!(ending(&hub, replica).is_none(), "no new work starts");
    assert!(!hub.draining(), "the drain waits for the tick");

    let ended = end_due(&db, Utc::now() + Span::minutes(11)).await;
    assert_eq!(ended.len(), 1);
    claim_and_tell(&db, &hub, replica, &ended[0]).await;
    let notice = ended[0].notice.clone().unwrap();
    assert_eq!(
        copies(&db, s, &notice).await,
        (1, 1),
        "queued for the session no replica owned"
    );
    assert!(
        waits::claim_untold(&db, Utc::now(), replica)
            .await
            .unwrap()
            .is_empty(),
        "and marked told"
    );
    assert!(!draining.is_finished());

    drop(tick);
    draining.await.unwrap();
    assert!(hub.draining());
    // What the tick finishing first avoided: once the hub drains, a session no replica owns can't be claimed to tell it.
    let other = sloppod_db::test_util::session(&db, "dev").await;
    assert!(!hub.notify(other, "sloppod: news".into()).await);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_forgejos_delivery_ends_waits_on_its_own_hosts_repository(db: PgPool) {
    const REPO: &str = "git.example.com/o/r";
    let s = session_on(&db, "dev", REPO).await;
    let on_github = session_on(&db, "dev", "o/r").await;
    let week = Utc::now() + Span::days(7);
    let merged = waits::insert(
        &db,
        s,
        "PR 42 to merge",
        week,
        &[event(
            "pull_request",
            REPO,
            Some("payload.action == 'closed' && payload.pull_request.merged"),
        )],
        None,
        None,
    )
    .await
    .unwrap();
    let github = waits::insert(
        &db,
        on_github,
        "GitHub's o/r",
        week,
        &[event("pull_request", "o/r", None)],
        None,
        None,
    )
    .await
    .unwrap();
    // Another owner's session waiting on the same repository: a delivery their own Forgejo didn't sign isn't theirs.
    let neighbours = session_on(&db, "neighbour", REPO).await;
    let theirs = waits::insert(
        &db,
        neighbours,
        "their PR 42",
        week,
        &[event("pull_request", REPO, None)],
        None,
        None,
    )
    .await
    .unwrap();
    let payload = json!({
        "action": "closed",
        "repository": {"full_name": "o/r", "html_url": "https://git.example.com/o/r"},
        "pull_request": {"number": 42, "merged": true, "html_url": "https://git.example.com/o/r/pulls/42"},
        "sender": {"id": 1, "login": "alice", "email": "alice@noreply.git.example.com", "avatar_url": "https://git.example.com/avatars/1"},
    });
    let at = |repo: &str| Delivery {
        repo: Some(repo.to_owned()),
        ..delivery(&["dev"], "pull_request", payload.clone())
    };
    // The same owner/name on another Forgejo is another repository.
    assert!(
        end_delivered(&db, &at("other.example.org/o/r"))
            .await
            .is_empty()
    );
    let ended = end_delivered(&db, &at(REPO)).await;
    assert_eq!(
        ended.iter().map(|w| w.id).collect::<Vec<_>>(),
        [merged.id],
        "not the wait on GitHub's o/r"
    );
    let notice = ended[0].notice.as_deref().unwrap();
    assert!(notice.contains(&format!("came on {REPO}")), "{notice}");
    assert!(
        notice.contains("https://git.example.com/o/r/pulls/42"),
        "{notice}"
    );
    // An account is its login, as on GitHub.
    assert!(
        notice.contains("\"sender\": \"alice\"") && !notice.contains("noreply"),
        "{notice}"
    );
    assert_eq!(waits::open(&db, on_github).await.unwrap()[0].id, github.id);
    assert_eq!(
        waits::open(&db, neighbours).await.unwrap()[0].id,
        theirs.id,
        "the neighbour's wait isn't ended by a delivery signed with dev's secret"
    );
}
