use chrono::Duration as Span;
use sloppod_contracts::Grant;
use uuid::Uuid;

use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A pull request as [`QUERY`] answers it: its head and the checks on it, each `[kind, name, status, conclusion]`, kind
/// `run` for a check run (status and conclusion as GitHub has them) or `status` for a commit status (its state as
/// status).
fn answer(state: &str, head: &str, checks: &[[&str; 4]]) -> Value {
    let nodes: Vec<Value> = checks
        .iter()
        .map(|[kind, name, status, conclusion]| match *kind {
            "status" => json!({"__typename": "StatusContext", "context": name, "state": status}),
            _ => json!({
                "__typename": "CheckRun",
                "databaseId": name,
                "name": name,
                "status": status,
                "conclusion": if conclusion.is_empty() { Value::Null } else { json!(conclusion) },
            }),
        })
        .collect();
    let rollup = if nodes.is_empty() {
        Value::Null
    } else {
        json!({"contexts": {"totalCount": nodes.len(), "nodes": nodes}})
    };
    json!({
        "state": state,
        "url": "https://github.com/o/r/pull/7",
        "headRefOid": head,
        "commits": {"nodes": [{"commit": {"oid": head, "statusCheckRollup": rollup}}]},
    })
}

const GREEN: &[[&str; 4]] = &[
    ["run", "test", "COMPLETED", "SUCCESS"],
    ["run", "docs", "COMPLETED", "SKIPPED"],
    ["status", "ci/external", "SUCCESS", ""],
];
const ONE_RED: &[[&str; 4]] = &[
    ["run", "test", "COMPLETED", "FAILURE"],
    ["run", "lint", "COMPLETED", "SUCCESS"],
];
const RUNNING: &[[&str; 4]] = &[
    ["run", "test", "IN_PROGRESS", ""],
    ["run", "lint", "COMPLETED", "SUCCESS"],
];
const RED_WHILE_RUNNING: &[[&str; 4]] = &[
    ["run", "test", "COMPLETED", "TIMED_OUT"],
    ["run", "images", "QUEUED", ""],
];

#[test]
fn checks_come_out_once_all_have_finished() {
    let seen = observe(&answer("OPEN", A, GREEN));
    assert_eq!(seen.head, A);
    assert_eq!(seen.checks.len(), 3);
    assert_eq!(seen.checks[1].outcome, "skipped");
    assert_eq!(verdict(&seen, "done"), Some(Verdict::Passed));
    assert_eq!(verdict(&seen, "failed"), Some(Verdict::Passed));

    let red = observe(&answer("OPEN", A, ONE_RED));
    assert_eq!(verdict(&red, "done"), Some(Verdict::Failed));

    let running = observe(&answer("OPEN", A, RUNNING));
    assert_eq!(running.checks[0].outcome, "in_progress");
    assert_eq!(verdict(&running, "done"), None);
    assert_eq!(verdict(&running, "failed"), None);

    // `failed` fires at the first failure; `done` waits for the rest.
    let early = observe(&answer("OPEN", A, RED_WHILE_RUNNING));
    assert_eq!(verdict(&early, "done"), None);
    assert_eq!(verdict(&early, "failed"), Some(Verdict::Failed));

    // A pending status is still running; one that errored failed.
    let pending = observe(&answer(
        "OPEN",
        A,
        &[["status", "ci/external", "PENDING", ""]],
    ));
    assert_eq!(verdict(&pending, "done"), None);
    let errored = observe(&answer(
        "OPEN",
        A,
        &[["status", "ci/external", "ERROR", ""]],
    ));
    assert_eq!(verdict(&errored, "done"), Some(Verdict::Failed));

    // No checks yet: CI may not have started on the head.
    let none = observe(&answer("OPEN", A, &[]));
    assert!(none.checks.is_empty());
    assert_eq!(verdict(&none, "done"), None);

    // More checks than were read: not all known to have finished.
    let mut many = answer("OPEN", A, GREEN);
    many["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["totalCount"] =
        json!(150);
    let many = observe(&many);
    assert!(many.partial);
    assert_eq!(verdict(&many, "done"), None);

    // Merged or closed ends it, whatever runs.
    let merged = observe(&answer("MERGED", A, RUNNING));
    assert_eq!(verdict(&merged, "done"), Some(Verdict::Closed));
}

#[test]
fn reads_what_wait_for_is_given_as_pull() {
    let pull = parse(&json!({"repo": " o/r ", "number": 7})).unwrap();
    assert_eq!(
        (pull.repo.as_str(), pull.number, pull.checks.as_str()),
        ("o/r", 7, "done")
    );
    assert_eq!(
        parse(&json!({"repo": "o/r", "number": "7", "checks": "failed"}))
            .unwrap()
            .checks,
        "failed"
    );
    for wrong in [
        json!({"repo": "o/r"}),
        json!({"repo": "o/r", "number": 0}),
        json!({"repo": "not a repo", "number": 7}),
        json!({"repo": "o/r", "number": 7, "checks": "green"}),
        json!("o/r#7"),
    ] {
        assert!(parse(&wrong).is_err(), "{wrong}");
    }
}

#[test]
fn deliveries_about_checks_or_the_head_touch_pull_requests() {
    let suite = json!({"action": "completed", "check_suite": {"head_sha": A.to_uppercase(), "pull_requests": [{"number": 7}]}});
    assert_eq!(
        touches("check_suite", &suite),
        Some((vec![7], vec![A.to_owned()]))
    );
    let run = json!({"action": "completed", "check_run": {"head_sha": A, "pull_requests": []}});
    assert_eq!(
        touches("check_run", &run),
        Some((vec![], vec![A.to_owned()]))
    );
    let workflow = json!({"action": "completed", "workflow_run": {"head_sha": A, "pull_requests": [{"number": 8}]}});
    assert_eq!(
        touches("workflow_run", &workflow),
        Some((vec![8], vec![A.to_owned()]))
    );
    let push = json!({"action": "synchronize", "pull_request": {"number": 7}});
    assert_eq!(touches("pull_request", &push), Some((vec![7], vec![])));
    let status = json!({"state": "success", "sha": A});
    assert_eq!(
        touches("status", &status),
        Some((vec![], vec![A.to_owned()]))
    );

    let started = json!({"action": "requested", "check_suite": {"head_sha": A}});
    assert_eq!(touches("check_suite", &started), None);
    assert_eq!(
        touches("status", &json!({"state": "pending", "sha": A})),
        None
    );
    assert_eq!(
        touches(
            "pull_request",
            &json!({"action": "labeled", "pull_request": {"number": 7}})
        ),
        None
    );
    assert_eq!(touches("issues", &json!({"action": "closed"})), None);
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

/// A time `minutes` after the wait was set.
fn at(minutes: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-13T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + Span::minutes(minutes)
}

async fn wait_on(db: &PgPool, session: Uuid, number: u64, checks: &str, head: &str) -> WaitRow {
    let pull = WaitPull {
        repo: "o/r".into(),
        number,
        checks: checks.into(),
        head: Some(head.into()),
        set_on: Some(head.into()),
        passed_at: None,
        passed_checks: None,
    };
    waits::insert_with(
        db,
        session,
        &format!("CI on #{number}"),
        Utc::now() + Span::days(1),
        &[],
        None,
        None,
        Some(&waits::NewPull {
            pull: &pull,
            next_at: at(0) + EVERY,
            read_at: at(0),
        }),
    )
    .await
    .unwrap()
}

async fn open_one(db: &PgPool, session: Uuid) -> WaitRow {
    let mut open = waits::open(db, session).await.unwrap();
    assert_eq!(open.len(), 1);
    open.remove(0)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wait_fires_once_its_checks_have_stayed_passed_on_the_head_it_moved_to(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let wait = wait_on(&db, s, 7, "done", A).await;
    assert_eq!(wait.to_api().pull.unwrap().head.as_deref(), Some(A));

    // Still running: nothing.
    let running = observe(&answer("OPEN", A, RUNNING));
    assert!(settle(&db, &wait, &running, at(1)).await.unwrap().is_none());

    // A push moved the head: the wait follows it, and the old head's checks don't count.
    let wait = open_one(&db, s).await;
    let moved = observe(&answer("OPEN", B, RUNNING));
    assert!(settle(&db, &wait, &moved, at(2)).await.unwrap().is_none());
    let wait = open_one(&db, s).await;
    let followed = wait.pull().unwrap();
    assert_eq!(followed.head.as_deref(), Some(B));
    assert_eq!(followed.set_on.as_deref(), Some(A));

    // All passed: not yet, in case another workflow's checks are still to appear; read again once they've settled.
    let green = observe(&answer("OPEN", B, GREEN));
    assert!(settle(&db, &wait, &green, at(3)).await.unwrap().is_none());
    let wait = open_one(&db, s).await;
    assert_eq!(wait.pull_next_at, Some(at(3) + SETTLE));
    assert!(settle(&db, &wait, &green, at(4)).await.unwrap().is_none());
    let wait = open_one(&db, s).await;

    let ended = settle(&db, &wait, &green, at(3) + SETTLE)
        .await
        .unwrap()
        .expect("fires once they've stayed passed");
    assert_eq!(ended.ended_how.as_deref(), Some("pull"));
    let fired = ended.fired.as_ref().unwrap();
    assert_eq!(fired["outcome"], "passed");
    assert_eq!(fired["head"], B);
    assert_eq!(
        fired["checks"][2],
        json!({"name": "ci/external", "outcome": "success"})
    );
    let notice = ended.notice.as_deref().unwrap();
    assert!(
        notice.contains(&wait.id.to_string()) && notice.contains("CI on #7"),
        "{notice}"
    );
    assert!(
        notice.contains(&format!("at its head commit {B}")),
        "{notice}"
    );
    assert!(notice.contains("moved its head from aaaaaaa"), "{notice}");
    assert!(
        notice.contains(" passed: all 3 checks finished and none failed"),
        "{notice}"
    );
    assert!(
        notice.contains("- test: success\n- docs: skipped\n- ci/external: success"),
        "{notice}"
    );
    assert!(notice.contains("https://github.com/o/r/pull/7"), "{notice}");

    // Once only.
    assert!(settle(&db, &wait, &green, at(10)).await.unwrap().is_none());
    assert!(waits::open(&db, s).await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_check_that_appears_after_all_passed_holds_the_wait_off(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let wait = wait_on(&db, s, 7, "done", A).await;
    let first = observe(&answer("OPEN", A, &GREEN[..1]));
    assert!(settle(&db, &wait, &first, at(1)).await.unwrap().is_none());
    // Another workflow published its check: running, so they must all pass again.
    let wait = open_one(&db, s).await;
    let more = observe(&answer(
        "OPEN",
        A,
        &[GREEN[0], ["run", "images", "QUEUED", ""]],
    ));
    assert!(settle(&db, &wait, &more, at(2)).await.unwrap().is_none());
    let wait = open_one(&db, s).await;
    assert_eq!(wait.pull().unwrap().passed_at, None);
    let all = observe(&answer(
        "OPEN",
        A,
        &[GREEN[0], ["run", "images", "COMPLETED", "FAILURE"]],
    ));
    let ended = settle(&db, &wait, &all, at(3)).await.unwrap().unwrap();
    assert_eq!(ended.fired.as_ref().unwrap()["outcome"], "failed");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_read_older_than_the_last_applied_is_dropped(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let wait = wait_on(&db, s, 7, "failed", A).await;
    // A read started at 2 saw A red, but one started at 3 that saw the push to B settled first.
    let newer = observe(&answer("OPEN", B, RUNNING));
    assert!(settle(&db, &wait, &newer, at(3)).await.unwrap().is_none());
    let stale = observe(&answer("OPEN", A, ONE_RED));
    assert!(settle(&db, &wait, &stale, at(2)).await.unwrap().is_none());
    let wait = open_one(&db, s).await;
    assert_eq!(wait.pull().unwrap().head.as_deref(), Some(B));
    assert_eq!(wait.pull_read_at, Some(at(3)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wait_fires_on_a_red_check_once_the_rest_finish_or_at_once(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let done = wait_on(&db, s, 7, "done", A).await;
    let failed = wait_on(&db, s, 8, "failed", A).await;

    let early = observe(&answer("OPEN", A, RED_WHILE_RUNNING));
    assert!(
        settle(&db, &done, &early, at(1)).await.unwrap().is_none(),
        "waits for the rest"
    );
    let ended = settle(&db, &failed, &early, at(1))
        .await
        .unwrap()
        .expect("fires at the first failure");
    let notice = ended.notice.as_deref().unwrap();
    assert!(
        notice.contains(" failed: 1 of 2 failed (test), and 1 still run"),
        "{notice}"
    );
    assert!(
        notice.contains("- test: timed_out\n- images: queued"),
        "{notice}"
    );
    assert!(!notice.contains("moved"), "{notice}");

    let done = waits::open(&db, s).await.unwrap().remove(0);
    let ended = settle(&db, &done, &observe(&answer("OPEN", A, ONE_RED)), at(2))
        .await
        .unwrap()
        .expect("a failure fires at once, once all have finished");
    assert_eq!(ended.fired.as_ref().unwrap()["outcome"], "failed");
    let notice = ended.notice.as_deref().unwrap();
    assert!(
        notice.contains(" failed: 1 of 2 failed (test)."),
        "{notice}"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_delivery_reads_the_pull_requests_it_names_or_whose_head_it_is_on(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let seven = wait_on(&db, s, 7, "done", A).await;
    let eight = wait_on(&db, s, 8, "done", B).await;
    let theirs = session_on(&db, "someone-else", "o/r").await;
    wait_on(&db, theirs, 7, "done", A).await;
    let delivery = |owners: &[&str], kind: &str, payload: Value| Delivery {
        owners: owners.iter().map(|o| (*o).to_owned()).collect(),
        kind: kind.into(),
        repo: payload["repository"]["full_name"]
            .as_str()
            .map(str::to_owned),
        payload,
    };
    let ids = |waits: Vec<WaitRow>| waits.iter().map(|w| w.id).collect::<Vec<_>>();

    let by_number = json!({"action": "completed", "repository": {"full_name": "O/R"},
        "check_suite": {"head_sha": "c".repeat(40), "pull_requests": [{"number": 7}]}});
    assert_eq!(
        ids(touched(&db, &delivery(&["dev"], "check_suite", by_number.clone())).await),
        [seven.id]
    );
    // A fork's pull request isn't named: its head commit is.
    let by_head = json!({"action": "completed", "repository": {"full_name": "o/r"},
        "workflow_run": {"head_sha": B, "pull_requests": []}});
    assert_eq!(
        ids(touched(&db, &delivery(&["dev"], "workflow_run", by_head)).await),
        [eight.id]
    );

    let mut elsewhere = by_number.clone();
    elsewhere["repository"]["full_name"] = json!("o/other");
    assert!(
        touched(&db, &delivery(&["dev"], "check_suite", elsewhere))
            .await
            .is_empty()
    );
    let mut started = by_number;
    started["action"] = json!("requested");
    assert!(
        touched(&db, &delivery(&["dev"], "check_suite", started))
            .await
            .is_empty()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn passing_settles_from_the_latest_read_applied(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let wait = wait_on(&db, s, 7, "done", A).await;
    let green = observe(&answer("OPEN", A, GREEN));
    assert!(settle(&db, &wait, &green, at(1)).await.unwrap().is_none());
    let passed = open_one(&db, s).await;
    // Two reads worked out from that row: one saw a check run again, and a later one saw it pass.
    let again = observe(&answer("OPEN", A, RUNNING));
    assert!(settle(&db, &passed, &again, at(4)).await.unwrap().is_none());
    assert!(
        settle(&db, &passed, &green, at(5)).await.unwrap().is_none(),
        "passing starts over from the read that saw it run"
    );
    let wait = open_one(&db, s).await;
    assert_eq!(
        wait.pull().unwrap().passed_at.as_deref(),
        Some(at(5).to_rfc3339().as_str())
    );
    assert!(
        settle(&db, &wait, &green, at(5) + SETTLE)
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn other_checks_passing_or_a_rerun_starts_passing_over(db: PgPool) {
    let s = session_on(&db, "dev", "o/r").await;
    let wait = wait_on(&db, s, 7, "done", A).await;
    let one = observe(&answer("OPEN", A, &GREEN[..1]));
    assert!(settle(&db, &wait, &one, at(1)).await.unwrap().is_none());
    // Another workflow started and finished between two reads: all still pass, but not the same checks.
    let two = observe(&answer(
        "OPEN",
        A,
        &[GREEN[0], ["run", "images", "COMPLETED", "SUCCESS"]],
    ));
    let wait = open_one(&db, s).await;
    assert!(
        settle(&db, &wait, &two, at(1) + SETTLE)
            .await
            .unwrap()
            .is_none()
    );
    let wait = open_one(&db, s).await;
    assert_eq!(
        wait.pull().unwrap().passed_at.as_deref(),
        Some((at(1) + SETTLE).to_rfc3339().as_str())
    );
    // A re-run of `test` finished: another run of it, so it starts over again.
    let mut rerun = answer(
        "OPEN",
        A,
        &[GREEN[0], ["run", "images", "COMPLETED", "SUCCESS"]],
    );
    rerun["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"][0]["databaseId"] =
        json!(99);
    let rerun = observe(&rerun);
    assert!(
        settle(&db, &wait, &rerun, at(1) + SETTLE * 2)
            .await
            .unwrap()
            .is_none()
    );
    let wait = open_one(&db, s).await;
    assert!(
        settle(&db, &wait, &rerun, at(1) + SETTLE * 3)
            .await
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_forgejos_checks_come_out_as_githubs_do() {
    let pull = |state| Pull {
        number: 7,
        url: "https://git.example.com/o/r/pulls/7".into(),
        title: "t".into(),
        body: String::new(),
        state,
        draft: false,
        author: "a".into(),
        base: "main".into(),
        head: "feature".into(),
        head_repo: Some("git.example.com/o/r".into()),
        head_sha: A.to_uppercase(),
    };
    let check = |name: &str, state| forge::Check {
        name: name.into(),
        state,
        url: Some(format!("https://git.example.com/o/r/actions/runs/{name}")),
    };
    let green = [
        check("build", CheckState::Success),
        check("test", CheckState::Success),
    ];
    let seen = observe_forgejo(&pull(PullState::Open), &green);
    assert_eq!(seen.head, A);
    assert_eq!(seen.url, "https://git.example.com/o/r/pulls/7");
    assert_eq!(verdict(&seen, "done"), Some(Verdict::Passed));

    let red_while_running = [
        check("build", CheckState::Failure),
        check("test", CheckState::Pending),
    ];
    let seen = observe_forgejo(&pull(PullState::Open), &red_while_running);
    assert_eq!(seen.checks[0].outcome, "failure");
    assert_eq!(verdict(&seen, "done"), None);
    assert_eq!(verdict(&seen, "failed"), Some(Verdict::Failed));
    assert_eq!(
        verdict(&observe_forgejo(&pull(PullState::Open), &[]), "done"),
        None
    );
    let merged = observe_forgejo(&pull(PullState::Merged), &red_while_running);
    assert_eq!(verdict(&merged, "done"), Some(Verdict::Closed));
    assert_eq!(merged.state, "MERGED");
}

#[test]
fn a_forgejos_pull_requests_and_deliveries_are_read() {
    let pull = parse(&json!({"repo": "git.example.com/o/r", "number": 7})).unwrap();
    assert_eq!(pull.repo, "git.example.com/o/r");
    for wrong in [
        "github.com/o/r",
        "git.example.com:3000/o/r",
        "git.example.com/o/r/x",
    ] {
        assert!(
            parse(&json!({"repo": wrong, "number": 7})).is_err(),
            "{wrong}"
        );
    }
    let pushed = json!({"action": "synchronized", "pull_request": {"number": 7}});
    assert_eq!(touches("pull_request", &pushed), Some((vec![7], vec![])));
    let run = json!({"action": "run_completed", "run": {"prettyref": "#7", "commit_sha": A.to_uppercase()}});
    assert_eq!(
        touches("workflow_run_failure", &run),
        Some((vec![7], vec![A.to_owned()]))
    );
    let on_branch = json!({"run": {"prettyref": "main", "commit_sha": A}});
    assert_eq!(
        touches("workflow_job_success", &on_branch),
        Some((vec![], vec![A.to_owned()]))
    );
    assert_eq!(touches("workflow_run_running", &run), None);
}
