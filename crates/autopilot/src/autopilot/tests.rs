use chrono::{Duration, Utc};
use serde_json::json;
use sloppod_protocol::api::{ReviewPolicy, SessionKind, StartingGrant};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::work::{self, Actor, ItemEdit, NewItem};

const DEV: Actor = Actor {
    user: "dev",
    session: None,
};

async fn item(db: &PgPool, graph: Uuid, title: &str, unattended: bool) -> Uuid {
    let item = work::create_item(
        db,
        DEV,
        graph,
        &NewItem {
            title: title.into(),
            description: String::new(),
            parent_id: None,
            after: None,
        },
    )
    .await
    .unwrap();
    if unattended {
        work::edit_item(
            db,
            DEV,
            item.id,
            &ItemEdit {
                title: None,
                description: None,
                unattended: Some(true),
            },
        )
        .await
        .unwrap();
    }
    item.id
}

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
    sqlx::query("update sessions set phase = $2 where id = $1")
        .bind(id)
        .bind(phase)
        .execute(db)
        .await
        .unwrap();
    id
}

async fn new_run(db: &PgPool, graph: Uuid, stopped: bool) -> Run {
    new_run_on(db, graph, stopped, Uuid::now_v7()).await
}

async fn new_run_on(db: &PgPool, graph: Uuid, stopped: bool, account: Uuid) -> Run {
    let run: Run = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at, stopped_at) \
         values ($1, $2, 'dev', $3, $4, $5) returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(account)
    .bind(Utc::now() + Duration::hours(5))
    .bind(stopped.then(Utc::now))
    .fetch_one(db)
    .await
    .unwrap();
    run
}

fn start(run: &Run) -> RunStart {
    RunStart {
        id: run.id,
        excluded_paths: default_excluded_paths(),
        auto_approve: run.auto_approve,
    }
}

fn started_item(pick: Pick) -> Option<Uuid> {
    match pick {
        Pick::Start(item) => Some(item.id),
        _ => None,
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_picks_the_first_ready_unattended_item_it_has_not_started(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));

    let attended = item(&db, graph, "to look at", false).await;
    let first = item(&db, graph, "first", true).await;
    let second = item(&db, graph, "second", true).await;
    // Only items marked unattended, by rank: the one ranked above it isn't.
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(first));

    // One something blocks isn't ready.
    work::add_block(&db, DEV, attended, first, None)
        .await
        .unwrap();
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(second));
    work::remove_block(&db, DEV, attended, first).await.unwrap();

    // Claimed by a session, it's active and off the frontier; started by this run and given up, it isn't started again.
    let session = session(&db, "starting").await;
    work::claim(&db, DEV, first, session).await.unwrap();
    adopt(&db, "dev", session, &start(&run), Some(first))
        .await
        .unwrap();
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(second));
    sqlx::query("update sessions set phase = 'stopped' where id = $1")
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
    crate::work::follow::sessions(&db, Some(session))
        .await
        .unwrap();
    let back = work::item(&db, "dev", first).await.unwrap().unwrap();
    assert_eq!(back.state, "open");
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(second));
    // A later run on the graph does start it.
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    let next = new_run(&db, graph, false).await;
    assert_eq!(started_item(pick(&db, &next).await.unwrap()), Some(first));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_wakes_what_earlier_runs_left_held_first(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let other = work::create_graph(&db, "dev", "other").await.unwrap().id;
    item(&db, graph, "ready", true).await;
    let account = Uuid::now_v7();
    let earlier = new_run_on(&db, graph, true, account).await;
    let elsewhere = new_run_on(&db, other, true, account).await;
    let held = session(&db, "parked").await;
    let theirs = session(&db, "parked").await;
    adopt(&db, "dev", held, &start(&earlier), None)
        .await
        .unwrap();
    adopt(&db, "dev", theirs, &start(&elsewhere), None)
        .await
        .unwrap();

    let run = new_run_on(&db, graph, false, account).await;
    // Only the graph's own, and only while held: once the run has taken it over, it's the run's.
    assert!(
        matches!(pick(&db, &run).await.unwrap(), Pick::Wake { session, .. } if session == held)
    );
    hold(&db, run.id, held, None, true).await.unwrap();
    assert!(!super::held(&db, held).await.unwrap());
    assert!(started_item(pick(&db, &run).await.unwrap()).is_some());
    let woken = run_sessions(&db, run.id).await.unwrap();
    assert_eq!(woken.len(), 1);
    assert!(woken[0].woken && woken[0].current);
    // The earlier run still lists it, as no longer its own.
    let before = run_sessions(&db, earlier.id).await.unwrap();
    assert!(!before[0].current);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_slot_is_held_by_a_session_that_is_not_parked(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    for phase in ["starting", "idle", "running", "parked", "stopped"] {
        let id = session(&db, phase).await;
        adopt(&db, "dev", id, &start(&run), None).await.unwrap();
    }
    let deleted = session(&db, "idle").await;
    adopt(&db, "dev", deleted, &start(&run), None)
        .await
        .unwrap();
    db::mark_deleted(&db, deleted).await.unwrap();
    // Not the run's.
    session(&db, "idle").await;
    assert_eq!(slots_taken(&db, run.id).await.unwrap(), 3);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_is_held_once_its_run_has_stopped_until_the_owner_wakes_it(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let id = session(&db, "parked").await;
    adopt(&db, "dev", id, &start(&run), None).await.unwrap();
    assert!(!held(&db, id).await.unwrap());
    // While the run goes, the owner waking it doesn't take it from the run.
    release_held(&db, id).await.unwrap();
    assert!(run_sessions(&db, run.id).await.unwrap()[0].current);

    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(held(&db, id).await.unwrap());
    release_held(&db, id).await.unwrap();
    assert!(!held(&db, id).await.unwrap());
}

/// The controller parks a held session that's up, but not one news about its own work woke while held: that one parks
/// once it has dealt with the news, as any session woken for news (ADR 32's note of 2026-12-10).
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_controller_leaves_a_held_session_woken_for_its_own_work_up(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let up = session(&db, "idle").await;
    let woken = session(&db, "parked").await;
    for id in [up, woken] {
        adopt(&db, "dev", id, &start(&run), None).await.unwrap();
    }
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(held_up(&db).await.unwrap(), [up]);

    // A conflict on its pull request wakes the parked one; starting, then in its turn, it's left alone.
    assert!(
        sloppod_db::autopilot::note_held_wake(&db, woken)
            .await
            .unwrap()
            .is_some()
    );
    for phase in ["starting", "idle"] {
        sqlx::query("update sessions set phase = $2 where id = $1")
            .bind(woken)
            .bind(phase)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(held_up(&db).await.unwrap(), [up]);
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_parked_autopilot_session_keeps_its_item(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let kept = item(&db, graph, "kept", true).await;
    let left = item(&db, graph, "left", true).await;
    let ours = session(&db, "idle").await;
    let ordinary = session(&db, "idle").await;
    work::claim(&db, DEV, kept, ours).await.unwrap();
    work::claim(&db, DEV, left, ordinary).await.unwrap();
    adopt(&db, "dev", ours, &start(&run), Some(kept))
        .await
        .unwrap();
    sqlx::query("update sessions set phase = 'parked'")
        .execute(&db)
        .await
        .unwrap();
    crate::work::follow::sessions(&db, None).await.unwrap();
    let state = async |id| work::item(&db, "dev", id).await.unwrap().unwrap().state;
    assert_eq!(state(kept).await, "active");
    assert_eq!(state(left).await, "open");
    // Held after the run, too; let go, it's like any parked session.
    sqlx::query("update autopilot_runs set stopped_at = now()")
        .execute(&db)
        .await
        .unwrap();
    crate::work::follow::sessions(&db, None).await.unwrap();
    assert_eq!(state(kept).await, "active");
    release_held(&db, ours).await.unwrap();
    crate::work::follow::sessions(&db, None).await.unwrap();
    assert_eq!(state(kept).await, "open");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_approves_its_sessions_pull_requests_and_stacks_short_of_the_paths_left_out(
    db: PgPool,
) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let id = session(&db, "starting").await;
    let other = session(&db, "starting").await;
    adopt(&db, "dev", id, &start(&run), None).await.unwrap();
    for kind in ["github.pr.create", "github.stack.create"] {
        let approval = db::matching_standing_approval(&db, "dev", kind, Some("a/b"), id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approval.edits, json!({"auto_merge": true}));
        assert_eq!(approval.excluded_paths, ["docs/adr/"]);
        assert!(
            db::matching_standing_approval(&db, "dev", kind, Some("a/b"), other)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        db::matching_standing_approval(&db, "dev", "github.issue.create", None, id)
            .await
            .unwrap()
            .is_none()
    );
}

async fn not_approving(db: &PgPool, run: &Run) -> Run {
    sqlx::query("update autopilot_runs set auto_approve = false where id = $1")
        .bind(run.id)
        .execute(db)
        .await
        .unwrap();
    reread(db, run).await
}

async fn approved(db: &PgPool, session: Uuid) -> bool {
    let mut covered = Vec::new();
    for kind in ["github.pr.create", "github.stack.create"] {
        covered.push(
            db::matching_standing_approval(db, "dev", kind, Some("a/b"), session)
                .await
                .unwrap()
                .is_some(),
        );
    }
    assert!(covered[0] == covered[1], "{covered:?}");
    covered[0]
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_that_does_not_approve_leaves_its_sessions_pull_requests_to_the_owner(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = not_approving(&db, &new_run(&db, graph, false).await).await;
    assert!(!run.auto_approve);
    let id = session(&db, "starting").await;
    adopt(&db, "dev", id, &start(&run), None).await.unwrap();
    // Held to the run all the same, with nothing to approve what it proposes: a reviewed pull request stays pending.
    assert_eq!(
        sqlx::query_scalar::<_, Option<Uuid>>("select autopilot_run from sessions where id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap(),
        Some(run.id)
    );
    assert!(!approved(&db, id).await);
}

async fn run_rows(db: &PgPool, session: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from standing_approvals where session_id = $1 \
         and kind in ('github.pr.create', 'github.stack.create')",
    )
    .bind(session)
    .fetch_one(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_woken_by_a_later_run_follows_that_runs_approval(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let earlier = new_run(&db, graph, true).await;
    let id = session(&db, "parked").await;
    adopt(&db, "dev", id, &start(&earlier), None).await.unwrap();
    assert!(approved(&db, id).await);
    // Another kind the owner approved for the session isn't the run's to hold back.
    let own =
        sloppod_db::test_util::approval(&db, "dev", "github.issue.create", None, Some(id)).await;

    // Held to a run that doesn't approve, its approvals don't apply, though they stay.
    let off = not_approving(&db, &new_run(&db, graph, true).await).await;
    hold(&db, off.id, id, None, true).await.unwrap();
    approve_woken(&db, "dev", id, &start(&off)).await.unwrap();
    assert!(!approved(&db, id).await);
    assert_eq!(
        db::matching_standing_approval(&db, "dev", "github.issue.create", None, id)
            .await
            .unwrap()
            .map(|a| a.id),
        Some(own)
    );

    // Woken by one that approves, the ones it had apply again: none are added.
    let on = new_run(&db, graph, true).await;
    hold(&db, on.id, id, None, true).await.unwrap();
    approve_woken(&db, "dev", id, &start(&on)).await.unwrap();
    assert!(approved(&db, id).await);
    assert_eq!(run_rows(&db, id).await, 2);

    // One started by a run that didn't approve gets the approval from the first that does, once.
    let started_off = session(&db, "parked").await;
    adopt(&db, "dev", started_off, &start(&off), None)
        .await
        .unwrap();
    assert_eq!(run_rows(&db, started_off).await, 0);
    let going = new_run(&db, graph, false).await;
    hold(&db, going.id, started_off, None, true).await.unwrap();
    // Held to it before it's woken, it goes without until the wake succeeds.
    assert!(!approved(&db, started_off).await);
    approve_woken(&db, "dev", started_off, &start(&going))
        .await
        .unwrap();
    approve_woken(&db, "dev", started_off, &start(&going))
        .await
        .unwrap();
    assert!(approved(&db, started_off).await);
    assert_eq!(run_rows(&db, started_off).await, 2);

    // Approvals the owner revoked stay revoked when a run that approves wakes it.
    for approval in db::standing_approvals(&db, "dev").await.unwrap() {
        if approval.session_id == Some(id) && approval.kind != "github.issue.create" {
            db::revoke_standing_approval(&db, "dev", approval.id)
                .await
                .unwrap();
        }
    }
    approve_woken(&db, "dev", id, &start(&going)).await.unwrap();
    assert!(!approved(&db, id).await);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_aimed_run_that_does_not_approve_is_not_stuck_while_its_pull_request_waits_for_the_owner(
    db: PgPool,
) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let blocker = item(&db, graph, "blocker", true).await;
    let target = item(&db, graph, "target", true).await;
    work::add_block(&db, DEV, blocker, target, None)
        .await
        .unwrap();
    let run = not_approving(&db, &aimed_run(&db, graph, target).await).await;
    // Its session on `blocker` proposed a pull request, which passed review and waits for the owner; the session
    // finished and was parked, leaving the item.
    let id = session(&db, "parked").await;
    adopt(&db, "dev", id, &start(&run), Some(blocker))
        .await
        .unwrap();
    let proposal = Uuid::now_v7();
    sqlx::query(
        "insert into proposals (id, session_id, kind, status, payload) \
         values ($1, $2, 'github.pr.create', 'pending', '{\"repo\": \"a/b\"}')",
    )
    .bind(proposal)
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    assert!(!approved(&db, id).await);
    let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
    let at = |hours: i64| now + Duration::hours(hours);
    // `blocker` was started by the run, so the target waits on the owner: still, the pending proposal moves it.
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));
    assert!(moving(&db, &run).await.unwrap());
    assert!(!nothing_ready(&db, &run, at(0)).await.unwrap().1);
    assert!(!nothing_ready(&db, &run, at(13)).await.unwrap().1);
    assert!(reread(&db, &run).await.stuck_since.is_none());

    // Once the owner approves it and it opens, the open pull request moves it as well.
    sqlx::query(
        "update proposals set status = 'executed', result = '{\"number\": 7}' where id = $1",
    )
    .bind(proposal)
    .execute(&db)
    .await
    .unwrap();
    assert!(moving(&db, &run).await.unwrap());
    assert!(!nothing_ready(&db, &run, at(26)).await.unwrap().1);
    assert!(reread(&db, &run).await.stuck_since.is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn settings_default_until_set_and_only_for_the_owners_graphs(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let defaults = settings(&db, "dev", graph).await.unwrap().unwrap();
    assert_eq!(defaults.slots, 2);
    assert_eq!(defaults.excluded_paths, ["docs/adr/"]);
    assert!(defaults.auto_approve);
    assert!(defaults.account.is_none());
    assert!(settings(&db, "eve", graph).await.unwrap().is_none());
    // One run per graph at a time.
    new_run(&db, graph, false).await;
    let second = sqlx::query(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at) values ($1, $2, 'dev', $3, now())",
    )
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(Uuid::now_v7())
    .execute(&db)
    .await;
    assert!(second.is_err());
}

#[test]
fn a_failed_listing_of_the_apps_repositories_starts_no_session() {
    let wanted = ["o/a".to_owned(), "o/b".to_owned()];
    let listing = || Ok(vec!["O/B".to_owned(), "o/a".to_owned()]);
    // A listing that fails is an error, which `launch` returns before it starts anything; the next pass tries again.
    let failed = starting_repos(Err(anyhow::anyhow!("403")), &[], &wanted, true, "item x");
    assert!(failed.is_err());
    // An item's first that's reachable, as GitHub spells it; a digest's every one.
    assert_eq!(
        starting_repos(listing(), &[], &wanted, true, "item x").unwrap(),
        ["o/a"]
    );
    assert_eq!(
        starting_repos(listing(), &[], &wanted[1..], true, "item x").unwrap(),
        ["O/B"]
    );
    assert_eq!(
        starting_repos(listing(), &[], &wanted, false, "run x").unwrap(),
        ["o/a", "O/B"]
    );
    // Reaching none of them, or wanting none, starts without one (ADR 1).
    assert!(
        starting_repos(Ok(vec!["o/c".into()]), &[], &wanted, true, "item x")
            .unwrap()
            .is_empty()
    );
    assert!(
        starting_repos(listing(), &[], &[], true, "item x")
            .unwrap()
            .is_empty()
    );
    // A repository the settings grant with a token is had without the App: a failed listing starts with it.
    let by_token = ["O/B".to_owned()];
    assert_eq!(
        starting_repos(
            Err(anyhow::anyhow!("403")),
            &by_token,
            &wanted,
            true,
            "item x"
        )
        .unwrap(),
        ["O/B"]
    );
    assert_eq!(
        starting_repos(Ok(vec![]), &by_token, &wanted, true, "item x").unwrap(),
        ["O/B"]
    );
}

#[test]
fn a_runs_session_starts_with_its_items_repository_the_settings_grants_and_track_on_the_graph() {
    let graph = Uuid::now_v7();
    let other = Uuid::now_v7();
    let grant = |capability: &str, params: serde_json::Value| StartingGrant {
        capability: capability.into(),
        params,
        credential: None,
    };
    let extra = vec![
        grant("repo", json!({"repo": "Bo0tzz/Sloppod"})),
        grant("repo", json!({"repo": "bo0tzz/dotfiles"})),
        grant("work", json!({"graph": graph.to_string(), "level": "plan"})),
        grant("work", json!({"graph": other.to_string(), "level": "read"})),
        grant("packages", serde_json::Value::Null),
    ];
    let wanted = starting_set(
        &["bo0tzz/sloppod".to_owned()],
        &["github"],
        &extra,
        graph,
        "track",
    );
    let named: Vec<String> = wanted
        .iter()
        .map(|g| format!("{} {}", g.capability, g.params))
        .collect();
    assert_eq!(
        named,
        [
            r#"repo {"repo":"bo0tzz/sloppod"}"#.to_owned(),
            "github null".to_owned(),
            r#"repo {"repo":"bo0tzz/dotfiles"}"#.to_owned(),
            format!(r#"work {{"graph":"{other}","level":"read"}}"#),
            "packages null".to_owned(),
            format!(r#"work {{"graph":"{graph}","level":"track"}}"#),
        ]
    );

    // A repository the settings grant with a token or named branches starts with that grant, first, as GitHub spells it.
    let token = Uuid::now_v7().to_string();
    let configured = vec![StartingGrant {
        capability: "repo".into(),
        params: json!({"repo": "Bo0tzz/Sloppod", "branches": "named"}),
        credential: Some(token.clone()),
    }];
    let wanted = starting_set(
        &["bo0tzz/sloppod".to_owned()],
        &["github"],
        &configured,
        graph,
        "track",
    );
    assert_eq!(wanted.len(), 3);
    assert_eq!(wanted[0].capability, "repo");
    assert_eq!(
        wanted[0].params,
        json!({"repo": "bo0tzz/sloppod", "branches": "named"})
    );
    assert_eq!(wanted[0].credential.as_deref(), Some(token.as_str()));
}

#[test]
fn the_first_message_says_nobody_is_there() {
    let now = Utc::now();
    let item = work::Item {
        id: Uuid::now_v7(),
        graph_id: Uuid::now_v7(),
        parent_id: None,
        title: "Fix the thing".into(),
        description: "Done means: the thing works.".into(),
        state: "open".into(),
        rank: 1.0,
        unattended: true,
        wrapped_up: None,
        blocked_until: None,
        settled_at: None,
        created_at: now,
        updated_at: now,
        links: vec![work::Link {
            id: Uuid::now_v7(),
            item_id: Uuid::now_v7(),
            kind: "issue".into(),
            target: "bo0tzz/sloppod#1".into(),
            role: "completes".into(),
            status: "open".into(),
            created_at: now,
            unfollowed: None,
        }],
        blocks: vec![],
        blocked_by: vec![],
        delays: Default::default(),
        waits_until: None,
        waits_only_until: None,
    };
    let text = first_message(&item, "sloppod", true, &default_excluded_paths());
    assert!(text.starts_with("Work on \"Fix the thing\".\n\nDone means: the thing works."));
    assert!(text.contains("- issue bo0tzz/sloppod#1 (completes)"));
    assert!(text.contains("nobody is there to answer"));
    assert!(text.contains("unless it touches `docs/adr/`"));
    assert!(text.contains("merges by itself"));

    // A run that doesn't approve says its work waits for the user, whatever the paths.
    let text = first_message(&item, "sloppod", false, &default_excluded_paths());
    assert!(text.contains("reviewed and then waits for the user to approve it."));
    assert!(!text.contains("merges by itself"));
    assert!(!text.contains("docs/adr/"));
}

async fn account(db: &PgPool, kind: &str, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into credentials (id, owner, kind, name, secret) values ($1, 'dev', $2, $3, '')",
    )
    .bind(id)
    .bind(kind)
    .bind(name)
    .execute(db)
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_takes_over_only_what_it_can_move_onto_its_account(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let work = account(&db, "claude", "Work").await;
    let personal = account(&db, "claude", "Personal").await;
    let endpoint = account(&db, "endpoint", "Local").await;
    let on_endpoint = session(&db, "parked").await;
    let on_work = session(&db, "parked").await;
    adopt(
        &db,
        "dev",
        on_endpoint,
        &start(&new_run_on(&db, graph, true, endpoint).await),
        None,
    )
    .await
    .unwrap();
    adopt(
        &db,
        "dev",
        on_work,
        &start(&new_run_on(&db, graph, true, work).await),
        None,
    )
    .await
    .unwrap();
    sqlx::query("insert into session_grants (id, session_id, capability, params) values ($1, $2, 'model', $3)")
        .bind(Uuid::now_v7())
        .bind(on_work)
        .bind(json!({"credentials": [work.to_string()]}))
        .execute(&db)
        .await
        .unwrap();

    // On another Claude account, the one held from a Claude account, not the one on an endpoint.
    let run = new_run_on(&db, graph, false, personal).await;
    let Pick::Wake { session, account } = pick(&db, &run).await.unwrap() else {
        panic!("nothing to wake");
    };
    assert_eq!((session, account), (on_work, work));
    let model_accounts = async || {
        let grants = db::get_session(&db, on_work)
            .await
            .unwrap()
            .unwrap()
            .grants();
        grants
            .iter()
            .find(|g| g.capability == "model")
            .unwrap()
            .params["credentials"]
            .clone()
    };
    let before = hold(&db, run.id, on_work, None, true).await.unwrap();
    let models = hand_over(&db, on_work, personal).await.unwrap();
    assert_eq!(model_accounts().await, json!([personal.to_string()]));

    // A wake that failed leaves it held as it was, on its own account, to be picked again: a later run on that
    // account doesn't move it, and must find it there.
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));
    unhold(&db, run.id, on_work, before, &models).await.unwrap();
    assert!(held(&db, on_work).await.unwrap());
    assert_eq!(model_accounts().await, json!([work.to_string()]));
    assert!(run_sessions(&db, run.id).await.unwrap().is_empty());
    assert!(
        matches!(pick(&db, &run).await.unwrap(), Pick::Wake { session, .. } if session == on_work)
    );
    // But not if something took it meanwhile.
    hold(&db, run.id, on_work, None, true).await.unwrap();
    release_held(&db, on_work).await.unwrap();
    sqlx::query("update sessions set autopilot_run = null where id = $1")
        .bind(on_work)
        .execute(&db)
        .await
        .unwrap();
    unhold(&db, run.id, on_work, before, &[]).await.unwrap();
    assert!(!held(&db, on_work).await.unwrap());

    // On the endpoint again, the one held from it.
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    let again = new_run_on(&db, graph, false, endpoint).await;
    assert!(
        matches!(pick(&db, &again).await.unwrap(), Pick::Wake { session, .. } if session == on_endpoint)
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_stops_going_once_stopped_or_past_its_end(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    assert!(still_starting(&db, run.id).await.unwrap());
    sqlx::query("update autopilot_runs set ends_at = now() - interval '1 second' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(!still_starting(&db, run.id).await.unwrap());
    let stopped = new_run(&db, graph, true).await;
    assert!(!still_starting(&db, stopped.id).await.unwrap());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_that_settled_by_itself_is_let_go_and_not_taken_over(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let account = Uuid::now_v7();
    let earlier = new_run_on(&db, graph, false, account).await;
    let id = session(&db, "parked").await;
    adopt(&db, "dev", id, &start(&earlier), None).await.unwrap();
    // The lifecycle's sweep settled it before the controller came to it.
    sqlx::query("update sessions set settled_at = now() where id = $1")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(earlier.id)
        .execute(&db)
        .await
        .unwrap();
    let run = new_run_on(&db, graph, false, account).await;
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));
    assert_eq!(release_settled(&db).await.unwrap(), 1);
    assert!(!held(&db, id).await.unwrap());
}

async fn wrap(db: &PgPool, item: Uuid, session: Uuid, run: Option<Uuid>) {
    work::wrap_up(
        db,
        Actor {
            user: "dev",
            session: Some(session),
        },
        item,
        &work::WrapUp {
            note: "tests pass; docs left".into(),
            session_id: session,
            repo: Some("bo0tzz/sloppod".into()),
            branch: Some("sloppod/0123abcd".into()),
            run_id: run,
            at: Utc::now(),
        },
    )
    .await
    .unwrap();
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn wrapped_up_items_come_first_but_not_in_the_run_that_wrapped_them(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let account = Uuid::now_v7();
    let first = item(&db, graph, "first", true).await;
    let second = item(&db, graph, "second", true).await;
    let run = new_run_on(&db, graph, false, account).await;
    // The run wakes a held session, which wraps up its item.
    let earlier = new_run_on(&db, graph, true, account).await;
    let id = session(&db, "parked").await;
    work::claim(&db, DEV, second, id).await.unwrap();
    adopt(&db, "dev", id, &start(&earlier), None).await.unwrap();
    // Claimed parked, before it was held; the database tells the runtime of the hold.
    crate::work::follow::sessions(&db, Some(id)).await.unwrap();
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Wake { session, .. } if session == id));
    hold(&db, run.id, id, None, true).await.unwrap();
    wrap(&db, second, id, Some(run.id)).await;
    // That run doesn't start it again.
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(first));

    // The next one starts it first, and doesn't wake the session that wrapped it up.
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(held(&db, id).await.unwrap());
    let next = new_run_on(&db, graph, false, account).await;
    assert_eq!(started_item(pick(&db, &next).await.unwrap()), Some(second));

    // The owner undoes the wrap-up: the session holds its item again, so the next run wakes it rather than leave the
    // item claimed by a session nobody wakes.
    let history = work::item_history(&db, "dev", second)
        .await
        .unwrap()
        .unwrap();
    let wrapped = history.iter().rfind(|e| e.kind == "wrap_up").unwrap();
    work::undo(&db, DEV, wrapped.id).await.unwrap();
    assert!(matches!(pick(&db, &next).await.unwrap(), Pick::Wake { session, .. } if session == id));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_starts_nothing_once_it_drains(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    assert!(still_starting(&db, run.id).await.unwrap());
    sqlx::query("update autopilot_runs set ends_at = now() + interval '19 minutes' where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert!(!still_starting(&db, run.id).await.unwrap());

    // Stopped to wrap up, a run drains now and ends once its sessions have had their notice.
    let other = new_run(
        &db,
        work::create_graph(&db, "dev", "h").await.unwrap().id,
        false,
    )
    .await;
    assert!(wind_down(&db, other.id).await.unwrap());
    let wound: Run = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where id = $1"
    )))
    .bind(other.id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(wound.stopped_at.is_none() && wound.stop_requested_at.is_some());
    assert!(wound.ends_at <= Utc::now() + DRAIN);
    assert!(!still_starting(&db, other.id).await.unwrap());
    assert_eq!(wound.stop_reason.as_deref(), Some("stopped"));
}

#[test]
fn a_wrapped_up_item_tells_the_next_session_where_to_carry_on() {
    let now = Utc::now();
    let earlier = Uuid::now_v7();
    let item = work::Item {
        id: Uuid::now_v7(),
        graph_id: Uuid::now_v7(),
        parent_id: None,
        title: "Fix the thing".into(),
        description: String::new(),
        state: "open".into(),
        rank: 1.0,
        unattended: true,
        wrapped_up: Some(sqlx::types::Json(work::WrapUp {
            note: "tests pass; docs left".into(),
            session_id: earlier,
            repo: Some("bo0tzz/sloppod".into()),
            branch: Some("sloppod/0123abcd".into()),
            run_id: None,
            at: now,
        })),
        blocked_until: None,
        settled_at: None,
        created_at: now,
        updated_at: now,
        links: vec![],
        blocks: vec![],
        blocked_by: vec![],
        delays: Default::default(),
        waits_until: None,
        waits_only_until: None,
    };
    let text = first_message(&item, "sloppod", true, &[]);
    assert!(text.contains(&format!("An earlier session ({earlier})")));
    assert!(text.contains("`git fetch origin sloppod/0123abcd`"));
    assert!(text.contains("tests pass; docs left"));

    let notice = wrap_up_notice(now + DRAIN, &[(item.id, item.title.clone())]);
    assert!(notice.starts_with("sloppod: "));
    assert!(notice.contains("`action: \"wrap_up\"`"));
    assert!(notice.contains(&format!("- Fix the thing ({})", item.id)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_runs_pace_counts_its_sessions_slot_time_and_goes_by_the_finished_ones(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let earlier = new_run(&db, graph, true).await;
    let run = new_run(&db, graph, false).await;
    assert_eq!(pace::last_added(&db, run.id).await.unwrap(), None);
    assert_eq!(pace::slot_time(&db, &run).await.unwrap(), None);

    // A session the earlier run saw through, holding a slot for 50 minutes.
    let done = session(&db, "parked").await;
    adopt(&db, "dev", done, &start(&earlier), None)
        .await
        .unwrap();
    sqlx::query("update autopilot_run_sessions set slot_seconds = 3000 where session_id = $1")
        .bind(done)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update sessions set settled_at = now(), autopilot_run = null where id = $1")
        .bind(done)
        .execute(&db)
        .await
        .unwrap();
    // This run has none finished yet: it goes by the earlier run's.
    assert_eq!(
        pace::slot_time(&db, &run).await.unwrap(),
        Some(Duration::minutes(50))
    );

    let working = session(&db, "working").await;
    let idle = session(&db, "idle").await;
    let parked = session(&db, "parked").await;
    adopt(&db, "dev", working, &start(&run), None)
        .await
        .unwrap();
    adopt(&db, "dev", idle, &start(&run), None).await.unwrap();
    adopt(&db, "dev", parked, &start(&run), None).await.unwrap();
    assert!(pace::last_added(&db, run.id).await.unwrap().is_some());
    // Every session holding a slot, in a turn or not, on a run going, is counted.
    for _ in 0..10 {
        assert!(
            pace::count_slots(&db, run.id, std::time::Duration::from_secs(60))
                .await
                .unwrap()
        );
        // A minute on.
        sqlx::query(
            "update autopilot_runs set slots_counted_at = slots_counted_at - interval '1 minute'",
        )
        .execute(&db)
        .await
        .unwrap();
    }
    let seconds = async |id: Uuid| -> i32 {
        sqlx::query_scalar("select slot_seconds from autopilot_run_sessions where session_id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(seconds(working).await, 600);
    assert_eq!(seconds(idle).await, 600);
    assert_eq!(seconds(parked).await, 0);
    assert_eq!(seconds(done).await, 3000);
    // The run's sessions show it.
    let shown: Vec<(Uuid, i32)> = run_sessions(&db, run.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.session_id, s.slot_seconds))
        .collect();
    assert_eq!(shown, vec![(working, 600), (idle, 600), (parked, 0)]);

    // Once one of its own finishes, it goes by its own; one with no slot time counted isn't averaged.
    sqlx::query("update sessions set settled_at = now(), phase = 'parked' where id = any($1)")
        .bind(vec![working, parked])
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        pace::slot_time(&db, &run).await.unwrap(),
        Some(Duration::minutes(10))
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_aimed_at_an_item_starts_and_wakes_only_what_it_needs(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    // Unrelated ranks first; `blocker` blocks `target`, and `unmarked` blocks `blocker` without being marked.
    let unrelated = item(&db, graph, "unrelated", true).await;
    let unmarked = item(&db, graph, "unmarked", false).await;
    let blocker = item(&db, graph, "blocker", true).await;
    let target = item(&db, graph, "target", true).await;
    work::add_block(&db, DEV, blocker, target, None)
        .await
        .unwrap();
    work::add_block(&db, DEV, unmarked, blocker, None)
        .await
        .unwrap();
    let needs: Vec<Uuid> = work::needs(&db, "dev", graph, target)
        .await
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(needs, [unmarked, blocker, target]);

    let account = Uuid::now_v7();
    let earlier = new_run_on(&db, graph, true, account).await;
    let off_aim = session(&db, "parked").await;
    work::claim(&db, DEV, unrelated, off_aim).await.unwrap();
    adopt(&db, "dev", off_aim, &start(&earlier), Some(unrelated))
        .await
        .unwrap();
    let run: Run = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at, target) \
         values ($1, $2, 'dev', $3, now() + interval '7 days', $4) returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(account)
    .bind(target)
    .fetch_one(&db)
    .await
    .unwrap();
    // The held session is on an item the target doesn't need, and `unmarked` isn't marked: nothing to do yet.
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));

    // Once `unmarked` is done, `blocker` is ready and needed.
    work::move_state(&db, DEV, unmarked, work::rules::State::Done)
        .await
        .unwrap();
    assert_eq!(started_item(pick(&db, &run).await.unwrap()), Some(blocker));

    // A held session linked to a needed item is woken first.
    let on_aim = session(&db, "parked").await;
    work::claim(&db, DEV, blocker, on_aim).await.unwrap();
    adopt(&db, "dev", on_aim, &start(&earlier), Some(blocker))
        .await
        .unwrap();
    crate::work::follow::sessions(&db, Some(on_aim))
        .await
        .unwrap();
    assert!(
        matches!(pick(&db, &run).await.unwrap(), Pick::Wake { session, .. } if session == on_aim)
    );
}

#[test]
fn a_groomer_gets_the_open_needed_items_that_are_not_marked() {
    let now = Utc::now();
    let item = |title: &str, state: &str, unattended: bool| work::Item {
        id: Uuid::now_v7(),
        graph_id: Uuid::nil(),
        parent_id: None,
        title: title.into(),
        description: String::new(),
        state: state.into(),
        rank: 1.0,
        unattended,
        wrapped_up: None,
        blocked_until: None,
        settled_at: None,
        created_at: now,
        updated_at: now,
        links: vec![],
        blocks: vec![],
        blocked_by: vec![],
        delays: Default::default(),
        waits_until: None,
        waits_only_until: None,
    };
    let needs = [
        item("unmarked", "open", false),
        item("marked", "open", true),
        item("someone's", "active", false),
        item("target", "open", false),
    ];
    let groomed = to_groom(&needs);
    let titles: Vec<&str> = groomed.iter().map(|i| i.title.as_str()).collect();
    assert_eq!(titles, ["unmarked", "target"]);

    let text = grooming_message(&needs[3], &groomed, "sloppod");
    assert!(text.starts_with("Groom what \"target\" needs"), "{text}");
    assert!(text.contains(&format!("- {} unmarked\n", needs[0].id)));
    assert!(!text.contains(&needs[1].id.to_string()));
    assert!(!text.contains(&needs[2].id.to_string()));
    assert!(text.contains("mark_unattended"));
    assert!(text.contains("Don't link this session to the items"));
    assert!(text.contains("The parts you split an item into are needed too"));
    assert!(text.contains("Before you stop, look at the target and what it waits on again"));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_grooming_only_while_its_groomer_is_at_it(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let mut run = new_run(&db, graph, false).await;
    assert!(!grooming(&db, &run).await.unwrap());

    let groomer = session(&db, "working").await;
    run.groomer = Some(groomer);
    assert!(grooming(&db, &run).await.unwrap());
    sqlx::query("update sessions set phase = 'idle' where id = $1")
        .bind(groomer)
        .execute(&db)
        .await
        .unwrap();
    assert!(grooming(&db, &run).await.unwrap());

    sqlx::query("update sessions set finished_at = now() where id = $1")
        .bind(groomer)
        .execute(&db)
        .await
        .unwrap();
    assert!(!grooming(&db, &run).await.unwrap(), "finished");

    for phase in ["parked", "stopped"] {
        run.groomer = Some(session(&db, phase).await);
        assert!(!grooming(&db, &run).await.unwrap(), "{phase}");
    }
    run.groomer = Some(session(&db, "idle").await);
    sqlx::query("update sessions set deleted_at = now() where id = $1")
        .bind(run.groomer)
        .execute(&db)
        .await
        .unwrap();
    assert!(!grooming(&db, &run).await.unwrap(), "deleted");
}

/// A Claude account of dev's with a quota: the five-hour window `five_hour` used, resetting at `five_hour_reset`, and the week
/// `week` used, resetting at `weekly_reset`.
async fn account_with_quota(
    db: &PgPool,
    five_hour: f64,
    five_hour_reset: chrono::DateTime<Utc>,
    week: f64,
    weekly_reset: chrono::DateTime<Utc>,
) -> Uuid {
    use crate::quota::{Observation, Window};
    use sloppod_protocol::api::QuotaStatus;
    let account = Uuid::now_v7();
    sqlx::query(
        "insert into credentials (id, owner, kind, name, secret, is_default) \
         values ($1, 'dev', 'claude', $1::text, '\\x00', false)",
    )
    .bind(account)
    .execute(db)
    .await
    .unwrap();
    let window = |utilization, resets_at| Window {
        utilization: Some(utilization),
        resets_at: Some(resets_at),
        status: QuotaStatus::Allowed,
        refused: None,
    };
    let report = Observation {
        banked: None,
        observed_at: Utc::now(),
        limited: false,
        resets_at: None,
        windows: [
            ("five_hour".to_owned(), window(five_hour, five_hour_reset)),
            ("seven_day".to_owned(), window(week, weekly_reset)),
        ]
        .into(),
    };
    crate::quota::store(db, account, &report).await.unwrap();
    account
}

async fn hand_over_to(db: &PgPool, graph: Uuid, account: Uuid, slots: i32) {
    sqlx::query("insert into autopilot_settings (graph_id, account, slots) values ($1, $2, $3)")
        .bind(graph)
        .bind(account)
        .bind(slots)
        .execute(db)
        .await
        .unwrap();
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_suggested_when_the_weekly_reset_is_near_and_enough_is_left(db: PgPool) {
    let now = Utc::now();
    let reset = now + Duration::hours(14);
    let account = account_with_quota(&db, 0.2, Utc::now() + Duration::hours(2), 0.55, reset).await;
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    // No graph hands the account over yet, and then one does with nothing ready to run unattended.
    assert!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .is_empty()
    );
    hand_over_to(&db, graph, account, 3).await;
    item(&db, graph, "to look at", false).await;
    assert!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .is_empty()
    );

    item(&db, graph, "to run", true).await;
    let suggested = suggest::suggested(&db, "dev", now, None)
        .await
        .unwrap()
        .suggestions;
    assert_eq!(suggested.len(), 1, "{suggested:?}");
    let s = &suggested[0];
    assert_eq!((s.account, s.graph_id), (account, graph));
    assert!((s.left - 0.45).abs() < 1e-9);
    assert_eq!(s.weekly_reset.unwrap().timestamp(), reset.timestamp());
    // The last boundary before the reset: two hours, then two more windows.
    let resets_at = crate::quota::for_credential(&db, account, now)
        .await
        .unwrap()
        .unwrap()
        .windows
        .into_iter()
        .find(|w| w.window == "five_hour")
        .and_then(|w| w.resets_at)
        .unwrap();
    let resets_at = chrono::DateTime::parse_from_rfc3339(&resets_at)
        .unwrap()
        .to_utc();
    assert_eq!(s.ends_at, resets_at + Duration::hours(10));
    assert_eq!(s.windows, 3);
    // Nothing to estimate by without a query API.
    assert_eq!((s.estimate, s.caps), (None, None));
    assert_eq!((s.slots, s.ready), (3, 1));
    assert_eq!(
        (s.rate_per_session, s.other_use_per_hour, s.need),
        (None, None, None)
    );

    // With one: over the week, the five-hour window rose 100% and the week 10% in 10 hours of a session holding a
    // slot, with no spend to fit, so a five-hour window is a tenth of the week, and three sessions fill one.
    use pace::test_util::{query_api, series};
    let id = account.to_string();
    let window = |name: &str| json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": id, "sloppod_quota_window": name});
    let base = query_api(vec![
        series(
            window("five_hour"),
            &[(0, 0.0), (300, 0.9), (301, 0.0), (600, 0.1)],
        ),
        series(window("seven_day"), &[(0, 0.3), (600, 0.4)]),
        series(
            json!({"__name__": "sloppod_autopilot_slots_taken", "sloppod_credential_id": id}),
            // A reading every 10 minutes, as a store answers a range query over a week.
            &(0..=60).map(|i| (i * 10, 1.0)).collect::<Vec<_>>(),
        ),
    ])
    .await;
    let http = reqwest::Client::new();
    let query = pace::Query {
        http: &http,
        base: &base,
    };
    let suggestion = async || {
        suggest::suggested(&db, "dev", now, Some(&query))
            .await
            .unwrap()
            .suggestions
            .remove(0)
    };
    let estimate = async || {
        let s = suggestion().await;
        assert_eq!(s.estimate, s.caps.map(|caps| caps.estimate()));
        s.estimate.unwrap()
    };
    // With no finished sessions to say what an item takes, by the windows alone: of the running window, what three
    // sessions spend in its two hours (60%, short of the 80% left), and two whole ones: 2.6 windows, 0.26 of the week,
    // short of the 45% left.
    let s = suggestion().await;
    let caps = s.caps.unwrap();
    assert_eq!(
        (caps.binding, caps.work, s.need),
        (suggest::Cap::Windows, None, None)
    );
    assert!((caps.week - 0.45).abs() < 1e-6, "{caps:?}");
    assert!((s.rate_per_session.unwrap() - 0.01).abs() < 1e-6, "{s:?}");
    assert_eq!(s.other_use_per_hour, Some(0.0));
    let windows = estimate().await;
    assert!((windows - 0.26).abs() < 1e-6, "{windows}");

    // An earlier run's session that held a slot for an hour has finished: the one item ready takes about that, 1%
    // of the week.
    let earlier = new_run_on(&db, graph, true, account).await;
    let done = session(&db, "parked").await;
    adopt(&db, "dev", done, &start(&earlier), None)
        .await
        .unwrap();
    sqlx::query("update autopilot_run_sessions set slot_seconds = 3600 where session_id = $1")
        .bind(done)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update sessions set settled_at = now(), autopilot_run = null where id = $1")
        .bind(done)
        .execute(&db)
        .await
        .unwrap();
    let s = suggestion().await;
    assert_eq!(s.caps.unwrap().binding, suggest::Cap::Work);
    assert!((s.need.unwrap() - 0.01).abs() < 1e-6, "{s:?}");
    let one = estimate().await;
    assert!((one - 0.01).abs() < 1e-6, "{one}");
    // A second one ready, a part of an item marked unattended: a parent with an open part waits on it, so two.
    let parent = item(&db, graph, "parent", true).await;
    let part = item(&db, graph, "part", true).await;
    sqlx::query("update work_items set parent_id = $1 where id = $2")
        .bind(parent)
        .bind(part)
        .execute(&db)
        .await
        .unwrap();
    let two = estimate().await;
    assert!((two - 0.02).abs() < 1e-6, "{two}");

    // A run going on the account: nothing to suggest.
    let going = new_run_on(&db, graph, false, account).await;
    assert!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .is_empty()
    );
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(going.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .len(),
        1
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_suggested_only_within_the_owners_prefs(db: PgPool) {
    let now = Utc::now();
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    item(&db, graph, "to run", true).await;
    // Too far off by the defaults, a day.
    let far = account_with_quota(
        &db,
        0.0,
        Utc::now() + Duration::hours(2),
        0.2,
        now + Duration::hours(30),
    )
    .await;
    hand_over_to(&db, graph, far, 2).await;
    assert!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .is_empty()
    );
    let prefs = suggest::Prefs { within_hours: 48 };
    suggest::save_prefs(&db, "dev", prefs).await.unwrap();
    assert_eq!(suggest::prefs(&db, "dev").await.unwrap(), prefs);
    assert_eq!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .len(),
        1
    );
    // Never.
    suggest::save_prefs(&db, "dev", suggest::Prefs { within_hours: 0 })
        .await
        .unwrap();
    assert!(
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .is_empty()
    );
    assert!(suggest::check_prefs(suggest::Prefs { within_hours: 200 }).is_err());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_suggested_with_any_of_the_week_left(db: PgPool) {
    let now = Utc::now();
    let suggested_with = async |week_used| {
        let account = account_with_quota(
            &db,
            0.0,
            now + Duration::hours(2),
            week_used,
            now + Duration::hours(12),
        )
        .await;
        let graph = work::create_graph(&db, "dev", &Uuid::now_v7().to_string())
            .await
            .unwrap()
            .id;
        hand_over_to(&db, graph, account, 2).await;
        item(&db, graph, "to run", true).await;
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .into_iter()
            .any(|s| s.account == account)
    };
    // About one and a half five-hour windows' worth, what burn mode is for.
    assert!(suggested_with(0.85).await);
    // Nothing left to spend.
    assert!(!suggested_with(1.0).await);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_suggested_run_ends_at_a_boundary_before_the_weekly_reset(db: PgPool) {
    let now = Utc::now();
    let first = now + Duration::hours(2);
    let suggested_for = async |weekly_reset| {
        let account = account_with_quota(&db, 0.2, first, 0.5, weekly_reset).await;
        let graph = work::create_graph(&db, "dev", &Uuid::now_v7().to_string())
            .await
            .unwrap()
            .id;
        hand_over_to(&db, graph, account, 2).await;
        item(&db, graph, "to run", true).await;
        suggest::suggested(&db, "dev", now, None)
            .await
            .unwrap()
            .suggestions
            .into_iter()
            .find(|s| s.account == account)
    };
    // Just before the second boundary: the first, not the one a picker's slack would take.
    let s = suggested_for(first + Duration::hours(5) - Duration::minutes(2))
        .await
        .unwrap();
    assert_eq!(s.ends_at.timestamp(), first.timestamp());
    assert_eq!(s.windows, 1);
    // Before the first boundary: no window to fill before it.
    assert!(suggested_for(first - Duration::minutes(30)).await.is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_suggestions_say_when_the_clock_alone_changes_them(db: PgPool) {
    let now = Utc::now();
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    item(&db, graph, "to run", true).await;
    let first = now + Duration::hours(2);
    // A day and six hours off: suggested once it's within the day.
    let far = account_with_quota(&db, 0.0, first, 0.2, now + Duration::hours(30)).await;
    hand_over_to(&db, graph, far, 2).await;
    let suggested = suggest::suggested(&db, "dev", now, None).await.unwrap();
    assert!(suggested.suggestions.is_empty());
    assert_eq!(
        suggested.recheck_at.map(|at| at.timestamp()),
        Some((now + Duration::hours(6)).timestamp())
    );
    // Suggested: until its run would be too short.
    let suggested = suggest::suggested(&db, "dev", now + Duration::hours(7), None)
        .await
        .unwrap();
    let s = &suggested.suggestions[0];
    assert_eq!(
        suggested.recheck_at,
        Some(s.ends_at - Duration::minutes(30))
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_stopped_runs_span_has_its_sessions_as_events_and_the_context_they_link_to(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let mut run = new_run(&db, graph, true).await;
    run.stop_reason = Some("done".into());
    let started = session(&db, "parked").await;
    let item = item(&db, graph, "a", true).await;
    hold(&db, run.id, started, Some(item), false).await.unwrap();
    sqlx::query("update autopilot_run_sessions set told_to_wrap_up_at = now() where run_id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();

    let span = run_span(&run, &run_sessions(&db, run.id).await.unwrap());
    assert_eq!(span.context, Some(crate::traces::autopilot_run(run.id)));
    assert_eq!(
        (span.start, Some(span.end)),
        (run.started_at, run.stopped_at)
    );
    assert!(
        span.attributes
            .contains(&KeyValue::new("sloppod.autopilot.end", "done"))
    );
    let events: Vec<_> = span.events.iter().map(|(name, ..)| *name).collect();
    assert_eq!(
        events,
        [
            "sloppod.autopilot.session",
            "sloppod.autopilot.told_to_wrap_up"
        ]
    );
    assert!(
        span.events[0]
            .2
            .contains(&KeyValue::new("sloppod.work_item", item.to_string()))
    );
}

async fn aimed_run(db: &PgPool, graph: Uuid, target: Uuid) -> Run {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at, target) \
         values ($1, $2, 'dev', $3, now() + interval '7 days', $4) returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(Uuid::now_v7())
    .bind(target)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn reread(db: &PgPool, run: &Run) -> Run {
    super::run(db, "dev", run.id).await.unwrap().unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_with_nothing_ready_says_what_it_waits_on(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    // `target` waits on `unmarked`, which the owner hasn't marked, and on `claimed`, which another session is on; its
    // part `part` is marked but blocked by `unmarked` too.
    let unmarked = item(&db, graph, "unmarked", false).await;
    let claimed = item(&db, graph, "claimed", true).await;
    let target = item(&db, graph, "target", false).await;
    let part = work::create_item(
        &db,
        DEV,
        graph,
        &NewItem {
            title: "part".into(),
            description: String::new(),
            parent_id: Some(target),
            after: None,
        },
    )
    .await
    .unwrap()
    .id;
    work::edit_item(
        &db,
        DEV,
        part,
        &ItemEdit {
            title: None,
            description: None,
            unattended: Some(true),
        },
    )
    .await
    .unwrap();
    work::add_block(&db, DEV, unmarked, part, None)
        .await
        .unwrap();
    work::add_block(&db, DEV, claimed, target, None)
        .await
        .unwrap();
    let elsewhere = session(&db, "working").await;
    work::claim(&db, DEV, claimed, elsewhere).await.unwrap();

    let run = aimed_run(&db, graph, target).await;
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));
    let (waiting, _) = nothing_ready(&db, &run, Utc::now()).await.unwrap();
    let mut got: Vec<(&str, &str, Option<Uuid>)> = waiting
        .iter()
        .map(|w| (w.title.as_str(), w.on.as_str(), w.session_id))
        .collect();
    got.sort();
    // The target waits on its part, which waits on `unmarked`.
    assert_eq!(
        got,
        [
            ("claimed", "session", Some(elsewhere)),
            ("unmarked", "owner", None)
        ]
    );
    let run = reread(&db, &run).await;
    assert_eq!(run.waiting_on.as_ref().map(|w| w.0.clone()), Some(waiting));

    // Starting something clears it.
    moved(&db, run.id, true).await.unwrap();
    assert!(reread(&db, &run).await.waiting_on.is_none());

    // A run until a time has no list of what it needs, and is never stuck.
    let until = new_run(
        &db,
        work::create_graph(&db, "dev", "h").await.unwrap().id,
        false,
    )
    .await;
    let later = Utc::now() + Duration::days(2);
    let (waiting, due) = nothing_ready(&db, &until, later).await.unwrap();
    assert!(waiting.is_empty());
    assert!(!due);
    let until = reread(&db, &until).await;
    assert_eq!(until.waiting_on.map(|w| w.0), Some(Vec::new()));
    assert!(until.stuck_since.is_none());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_aimed_run_says_its_target_waits_on_a_date_and_isnt_stuck_before_it(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let target = item(&db, graph, "target", true).await;
    let in_two_days = Utc::now() + Duration::days(2);
    work::block_until(&db, DEV, target, Some(in_two_days))
        .await
        .unwrap();
    let run = aimed_run(&db, graph, target).await;
    assert!(matches!(pick(&db, &run).await.unwrap(), Pick::Nothing));
    let (waiting, _) = nothing_ready(&db, &run, Utc::now()).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (waiting[0].on.as_str(), waiting[0].item_id),
        ("time", target)
    );
    assert!(waiting[0].until.is_some());
    // The date comes before the run ends, so time moves it: never stuck.
    assert!(
        !nothing_ready(&db, &run, Utc::now() + Duration::hours(13))
            .await
            .unwrap()
            .1
    );
    assert!(reread(&db, &run).await.stuck_since.is_none());

    // Waiting past the run's end, it is stuck.
    work::block_until(&db, DEV, target, Some(Utc::now() + Duration::days(30)))
        .await
        .unwrap();
    assert!(!nothing_ready(&db, &run, Utc::now()).await.unwrap().1);
    assert!(reread(&db, &run).await.stuck_since.is_some());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_date_doesnt_keep_a_run_going_while_work_still_holds_its_item(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let unmarked = item(&db, graph, "unmarked", false).await;
    let target = item(&db, graph, "target", true).await;
    work::add_block(&db, DEV, unmarked, target, None)
        .await
        .unwrap();
    work::block_until(&db, DEV, target, Some(Utc::now() + Duration::days(2)))
        .await
        .unwrap();
    let run = aimed_run(&db, graph, target).await;
    let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
    let (waiting, due) = nothing_ready(&db, &run, now).await.unwrap();
    // Its date passing wouldn't make the target ready: the blocker on the owner still holds it.
    let got: Vec<(&str, &str)> = waiting
        .iter()
        .map(|w| (w.title.as_str(), w.on.as_str()))
        .collect();
    assert_eq!(got, [("unmarked", "owner")]);
    assert!(!due);
    assert!(
        nothing_ready(&db, &run, now + Duration::hours(12))
            .await
            .unwrap()
            .1,
        "stuck for 12 hours"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_aimed_run_stuck_on_the_owner_ends_after_a_while(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let unmarked = item(&db, graph, "unmarked", false).await;
    let other = item(&db, graph, "other", false).await;
    let target = item(&db, graph, "target", true).await;
    work::add_block(&db, DEV, unmarked, target, None)
        .await
        .unwrap();
    work::add_block(&db, DEV, other, target, None)
        .await
        .unwrap();
    let run = aimed_run(&db, graph, target).await;
    let now = chrono::SubsecRound::trunc_subsecs(Utc::now(), 0);
    let at = |hours: i64| now + Duration::hours(hours);

    assert!(!nothing_ready(&db, &run, at(0)).await.unwrap().1);
    assert_eq!(reread(&db, &run).await.stuck_since, Some(at(0)));
    assert!(!nothing_ready(&db, &run, at(11)).await.unwrap().1);
    assert!(
        nothing_ready(&db, &run, at(12)).await.unwrap().1,
        "stuck for 12 hours"
    );

    // What it waits on changing, as when the owner finishes an item, starts the clock again.
    work::move_state(&db, DEV, other, work::rules::State::Done)
        .await
        .unwrap();
    assert!(!nothing_ready(&db, &run, at(12)).await.unwrap().1);
    assert_eq!(reread(&db, &run).await.stuck_since, Some(at(12)));
    assert!(!nothing_ready(&db, &run, at(23)).await.unwrap().1);
    assert!(nothing_ready(&db, &run, at(24)).await.unwrap().1);

    // A session of its holding a slot moves it, and starts the clock again.
    let session = session(&db, "idle").await;
    adopt(&db, "dev", session, &start(&run), None)
        .await
        .unwrap();
    assert!(moving(&db, &run).await.unwrap());
    moved(&db, run.id, false).await.unwrap();
    assert!(reread(&db, &run).await.stuck_since.is_none());
    assert!(!nothing_ready(&db, &run, at(30)).await.unwrap().1);
    assert!(reread(&db, &run).await.stuck_since.is_none());

    // Parked, it moves the run only while it's on an item.
    let park = |phase: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query("update sessions set phase = $2 where id = $1")
                .bind(session)
                .bind(phase)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    park("parked").await;
    assert!(!moving(&db, &run).await.unwrap());
    work::claim(&db, DEV, unmarked, session).await.unwrap();
    assert!(moving(&db, &run).await.unwrap());
    sqlx::query("update work_links set status = 'abandoned' where target = $1")
        .bind(session.to_string())
        .execute(&db)
        .await
        .unwrap();
    assert!(!moving(&db, &run).await.unwrap());

    // Nor while a proposal of its waits, or its groomer is at it.
    let proposal = Uuid::now_v7();
    sqlx::query(
        "insert into proposals (id, session_id, kind, status, payload) values ($1, $2, 'github.pr.create', 'pending', '{}')",
    )
    .bind(proposal)
    .bind(session)
    .execute(&db)
    .await
    .unwrap();
    assert!(moving(&db, &run).await.unwrap());
    sqlx::query("update proposals set status = 'withdrawn' where id = $1")
        .bind(proposal)
        .execute(&db)
        .await
        .unwrap();
    assert!(!moving(&db, &run).await.unwrap());
    let mut groomed = run.clone();
    groomed.groomer = Some(super::tests::session(&db, "working").await);
    assert!(moving(&db, &groomed).await.unwrap());

    // The clock is on the row, so a restart picks it up.
    assert!(!nothing_ready(&db, &run, at(31)).await.unwrap().1);
    assert!(nothing_ready(&db, &run, at(43)).await.unwrap().1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_holding_a_slot_restarts_the_stuck_clock_before_anything_else_in_a_pass(
    db: PgPool,
) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let unmarked = item(&db, graph, "unmarked", false).await;
    let target = item(&db, graph, "target", true).await;
    work::add_block(&db, DEV, unmarked, target, None)
        .await
        .unwrap();
    let run = aimed_run(&db, graph, target).await;
    nothing_ready(&db, &run, Utc::now() - Duration::hours(11))
        .await
        .unwrap();
    assert!(reread(&db, &run).await.stuck_since.is_some());

    // No slot held: the clock and what it waits on stay.
    assert_eq!(taken_now(&db, run.id, 2).await.unwrap(), 0);
    assert!(reread(&db, &run).await.stuck_since.is_some());

    // A session of its holding one of two slots, as a pass sees first thing, even one that then can't measure its
    // account: the clock is reset, and what it waits on for the other slot stays.
    let session = session(&db, "working").await;
    adopt(&db, "dev", session, &start(&run), None)
        .await
        .unwrap();
    assert_eq!(taken_now(&db, run.id, 2).await.unwrap(), 1);
    let now = reread(&db, &run).await;
    assert!(now.stuck_since.is_none());
    assert!(now.waiting_on.is_some());

    // With every slot taken, what it waited on for a free one is out of date too.
    assert_eq!(taken_now(&db, run.id, 1).await.unwrap(), 1);
    assert!(reread(&db, &run).await.waiting_on.is_none());

    // Parked again without an item, a nothing-ready pass starts the clock over rather than ending the run.
    sqlx::query("update sessions set phase = 'parked' where id = $1")
        .bind(session)
        .execute(&db)
        .await
        .unwrap();
    assert!(!nothing_ready(&db, &run, Utc::now()).await.unwrap().1);
}

/// Two replicas' passes (ADR 38): one at a time goes over a run, however long it takes (a pause doesn't lose its lock),
/// and the owner's stop waits for it.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pass_on_one_replica_holds_a_run_against_another_and_the_owners_stop(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let (a, b) = (Locks::default(), Locks::default());
    let passing = lock_run(&a, &db, run.id).await.unwrap();
    let other = tokio::spawn({
        let db = db.clone();
        async move { lock_run(&b, &db, run.id).await.map(drop) }
    });
    let stopping = tokio::spawn({
        let db = db.clone();
        async move { wind_down(&db, run.id).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!other.is_finished(), "the other replica's pass waits");
    assert!(!stopping.is_finished(), "the owner's stop waits");
    assert!(reread(&db, &run).await.stop_requested_at.is_none());
    drop(passing);
    let wait = std::time::Duration::from_secs(5);
    tokio::time::timeout(wait, other)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(wait, stopping)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
}

/// Passes on two replicas in the same minute count it once (ADR 38).
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn passes_in_the_same_minute_count_it_once(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    let working = session(&db, "working").await;
    adopt(&db, "dev", working, &start(&run), None)
        .await
        .unwrap();
    let every = std::time::Duration::from_secs(60);
    let (one, two) = tokio::join!(
        pace::count_slots(&db, run.id, every),
        pace::count_slots(&db, run.id, every)
    );
    assert!(one.unwrap() ^ two.unwrap(), "exactly one pass counts it");
    assert!(!pace::count_slots(&db, run.id, every).await.unwrap());
    // The next minute of the clock is counted, however soon after.
    sqlx::query(
        "update autopilot_runs set slots_counted_at = slots_counted_at - interval '1 minute'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(pace::count_slots(&db, run.id, every).await.unwrap());
    let seconds: i32 =
        sqlx::query_scalar("select slot_seconds from autopilot_run_sessions where session_id = $1")
            .bind(working)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(seconds, 120);
}

/// Two passes that both find a run's digest due start one digest session, one held up by GitHub is tried again, and one
/// that failed isn't (ADR 38).
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn two_passes_start_one_digest(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, true).await;
    let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
    let (took_a, took_b) = tokio::join!(digest::take(&db, run.id, a), digest::take(&db, run.id, b));
    let (took_a, took_b) = (took_a.unwrap(), took_b.unwrap());
    assert!(took_a ^ took_b, "exactly one of them takes it");
    let (taken, lost) = if took_a { (a, b) } else { (b, a) };
    assert_eq!(reread(&db, &run).await.digest_session, Some(taken));
    assert!(!digest::take(&db, run.id, Uuid::now_v7()).await.unwrap());

    // One that GitHub's listing held up is let go without an error, so it's taken again; another's isn't let go.
    digest::release(&db, run.id, lost).await.unwrap();
    assert_eq!(reread(&db, &run).await.digest_session, Some(taken));
    digest::release(&db, run.id, taken).await.unwrap();
    let after = reread(&db, &run).await;
    assert_eq!(after.digest_session, None);
    assert_eq!(after.digest_error, None);
    let again = Uuid::now_v7();
    assert!(digest::take(&db, run.id, again).await.unwrap());
    let taken = again;

    // The loser's failure, if it had one, doesn't touch the winner's.
    digest::failed(&db, run.id, lost, "no").await.unwrap();
    assert_eq!(reread(&db, &run).await.digest_session, Some(taken));
    // The winner's failure lets it go and is recorded at once: it isn't taken again.
    digest::failed(&db, run.id, taken, "no").await.unwrap();
    let after = reread(&db, &run).await;
    assert_eq!(after.digest_session, None);
    assert_eq!(after.digest_error.as_deref(), Some("no"));
    assert!(!digest::take(&db, run.id, Uuid::now_v7()).await.unwrap());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_passed_over_once_a_minute_across_replicas(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    assert!(take_pass(&db, run.id, false).await.unwrap());
    assert!(
        !take_pass(&db, run.id, false).await.unwrap(),
        "another replica's tick leaves it"
    );
    assert!(
        take_pass(&db, run.id, true).await.unwrap(),
        "the owner's start or wind-down passes it at once"
    );
    sqlx::query(
        "update autopilot_runs set passed_at = now() - interval '55 seconds' where id = $1",
    )
    .bind(run.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(
        take_pass(&db, run.id, false).await.unwrap(),
        "a minute on, it's due"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_runs_pace_is_read_back_by_any_replica_while_it_goes(db: PgPool) {
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    let run = new_run(&db, graph, false).await;
    assert_eq!(pace::last(&db, run.id).await.unwrap(), None);
    let (pass, _, _) = pace::test_util::a_full_pass();
    let mut kept = pass.decisions.last().unwrap().pace.clone();
    pace::keep(&db, run.id, &kept).await.unwrap();
    // What isn't shown isn't kept.
    kept.waiting_for = None;
    kept.spent = false;
    let read = pace::last(&db, run.id).await.unwrap().unwrap();
    assert_eq!(read, kept);
    assert_eq!(read.rate_by, Some("spend"));
    assert_eq!((read.per_dollar, read.baseline), (Some(0.01), Some(0.02)));
    pace::load(&db).await.unwrap();
    assert!(
        pace::paces()
            .iter()
            .any(|(id, paced)| *id == run.id && paced.pace == kept)
    );
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(pace::last(&db, run.id).await.unwrap(), None);
    pace::load(&db).await.unwrap();
    assert!(
        pace::paces().iter().all(|(id, _)| *id != run.id),
        "a stopped run isn't reported"
    );
}

/// Says the account holds one reset of its limits, refilling both windows, that expires at `expires_at`.
async fn hold_reset(db: &PgPool, account: Uuid, expires_at: chrono::DateTime<Utc>) {
    use crate::quota::{Banked, BankedReset, Observation};
    let report = Observation {
        banked: Some(Banked {
            count: 1,
            resets: vec![BankedReset {
                id: "r".into(),
                kind: "codex_rate_limits".into(),
                label: None,
                count: 1,
                expires_at: Some(expires_at),
                clears: Some(vec!["five_hour".into(), "seven_day".into()]),
                usable_now: None,
                use_requires_limit: None,
            }],
        }),
        observed_at: Utc::now(),
        limited: false,
        resets_at: None,
        windows: Default::default(),
    };
    crate::quota::store(db, account, &report).await.unwrap();
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_run_is_suggested_until_a_held_reset_expires(db: PgPool) {
    let now = Utc::now();
    let graph = work::create_graph(&db, "dev", "g").await.unwrap().id;
    item(&db, graph, "to run", true).await;
    // The week is used up and resets in three days, too far off to suggest a run until then.
    let account = account_with_quota(
        &db,
        0.3,
        now + Duration::hours(2),
        1.0,
        now + Duration::hours(72),
    )
    .await;
    hand_over_to(&db, graph, account, 2).await;
    let suggested = suggest::suggested(&db, "dev", now, None).await.unwrap();
    assert!(suggested.suggestions.is_empty());

    // A reset it holds expires in a day and a half: looked at again once that's within the prefs' day.
    let expires_at = now + Duration::hours(36);
    hold_reset(&db, account, expires_at).await;
    let suggested = suggest::suggested(&db, "dev", now, None).await.unwrap();
    assert!(suggested.suggestions.is_empty());
    let recheck = suggested.recheck_at.unwrap();
    assert!(
        (recheck - (expires_at - Duration::hours(24)))
            .num_seconds()
            .abs()
            <= 1
    );

    // Within it: a run until the reset expires, not at a boundary, into the window it falls in.
    let later = now + Duration::hours(13);
    let suggested = suggest::suggested(&db, "dev", later, None)
        .await
        .unwrap()
        .suggestions;
    assert_eq!(suggested.len(), 1, "{suggested:?}");
    let s = &suggested[0];
    assert_eq!(s.until, suggest::SuggestedEnd::ResetExpiry);
    assert_eq!(s.ends_at.timestamp(), expires_at.timestamp());
    assert_eq!(s.resets_expiring, 1);
    // From 13 hours on, with no window running (the one reported reset at 2 hours), boundaries at 18, 23, 28 and 33
    // hours, and the window from 33 to the expiry at 36.
    assert_eq!(s.windows, 5);

    // The weekly reset nearer than the expiry, with some of the week left: the run until the weekly reset comes first.
    let soon = account_with_quota(
        &db,
        0.3,
        now + Duration::hours(2),
        0.5,
        now + Duration::hours(12),
    )
    .await;
    hold_reset(&db, soon, now + Duration::hours(20)).await;
    let other = work::create_graph(&db, "dev", "h").await.unwrap().id;
    item(&db, other, "to run", true).await;
    hand_over_to(&db, other, soon, 2).await;
    let suggested = suggest::suggested(&db, "dev", now, None)
        .await
        .unwrap()
        .suggestions;
    let s = suggested.iter().find(|s| s.account == soon).unwrap();
    assert_eq!(s.until, suggest::SuggestedEnd::WeeklyReset);
    assert_eq!(s.resets_expiring, 0);

    // With the weekly reset passed and not reported again yet, a held reset expiring is still suggested, without an
    // estimate for want of the week it would spend.
    let unknown = account_with_quota(
        &db,
        0.3,
        now + Duration::hours(2),
        0.5,
        now - Duration::hours(1),
    )
    .await;
    hold_reset(&db, unknown, now + Duration::hours(8)).await;
    let third = work::create_graph(&db, "dev", "i").await.unwrap().id;
    item(&db, third, "to run", true).await;
    hand_over_to(&db, third, unknown, 2).await;
    let suggested = suggest::suggested(&db, "dev", now, None)
        .await
        .unwrap()
        .suggestions;
    let s = suggested.iter().find(|s| s.account == unknown).unwrap();
    assert_eq!(s.until, suggest::SuggestedEnd::ResetExpiry);
    assert_eq!(s.weekly_reset, None);
    assert_eq!(s.caps, None);
}
