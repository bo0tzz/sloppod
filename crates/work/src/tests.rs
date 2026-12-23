use chrono::{Timelike, Utc};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::rules::{LinkKind, LinkStatus, Role, State};
use super::*;

const DEV: Actor = Actor {
    user: "dev",
    session: None,
};

fn new_item(title: &str, parent: Option<Uuid>) -> NewItem {
    NewItem {
        title: title.into(),
        description: String::new(),
        parent_id: parent,
        after: None,
    }
}

async fn add(db: &PgPool, graph: Uuid, title: &str, parent: Option<Uuid>) -> Item {
    create_item(db, DEV, graph, &new_item(title, parent))
        .await
        .unwrap()
}

async fn state(db: &PgPool, id: Uuid) -> String {
    item(db, "dev", id).await.unwrap().unwrap().state
}

async fn ready(db: &PgPool, graph: Uuid) -> Vec<String> {
    frontier(db, "dev", graph)
        .await
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|item| item.title)
        .collect()
}

fn pull(target: &str) -> NewLink {
    NewLink {
        kind: LinkKind::PullRequest,
        target: target.into(),
        role: Role::Completes,
    }
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn graphs_are_their_owners_own(db: PgPool) {
    let graph = create_graph(&db, "dev", " sloppod ").await.unwrap();
    assert_eq!(graph.name, "sloppod");
    assert!(matches!(
        create_graph(&db, "dev", "sloppod").await,
        Err(WorkError::Conflict(_))
    ));
    assert!(matches!(
        create_graph(&db, "dev", " ").await,
        Err(WorkError::Invalid(_))
    ));
    // Someone else has their own namespace, and can't see or change this one.
    create_graph(&db, "eve", "sloppod").await.unwrap();
    assert!(super::graph(&db, "eve", graph.id).await.unwrap().is_none());
    let eve = Actor {
        user: "eve",
        session: None,
    };
    assert!(matches!(
        create_item(&db, eve, graph.id, &new_item("x", None)).await,
        Err(WorkError::NotFound)
    ));
    let item = add(&db, graph.id, "mine", None).await;
    assert!(super::item(&db, "eve", item.id).await.unwrap().is_none());
    assert!(matches!(
        edit_item(
            &db,
            eve,
            item.id,
            &ItemEdit {
                title: Some("x".into()),
                description: None,
                unattended: None,
            }
        )
        .await,
        Err(WorkError::NotFound)
    ));
    assert!(matches!(
        delete_graph(&db, "eve", graph.id).await,
        Err(WorkError::NotFound)
    ));

    let renamed = rename_graph(&db, DEV, graph.id, "work").await.unwrap();
    assert_eq!(renamed.name, "work");
    delete_graph(&db, "dev", graph.id).await.unwrap();
    assert!(super::item(&db, "dev", item.id).await.unwrap().is_none());
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_graph_is_not_deleted_under_a_running_autopilot(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let run = Uuid::now_v7();
    sqlx::query(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at) \
         values ($1, $2, 'dev', $3, now() + interval '1 hour')",
    )
    .bind(run)
    .bind(graph)
    .bind(Uuid::now_v7())
    .execute(&db)
    .await
    .unwrap();
    let Err(WorkError::Conflict(message)) = delete_graph(&db, "dev", graph).await else {
        panic!("deleted under a running autopilot");
    };
    assert!(message.contains("stop it"), "{message}");
    assert!(super::graph(&db, "dev", graph).await.unwrap().is_some());

    // A run that has stopped goes with the graph.
    sqlx::query("update autopilot_runs set stopped_at = now() where id = $1")
        .bind(run)
        .execute(&db)
        .await
        .unwrap();
    delete_graph(&db, "dev", graph).await.unwrap();
    let left: i64 = sqlx::query_scalar("select count(*) from autopilot_runs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn the_frontier_follows_blocks_parts_and_ranks(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let design = add(&db, graph, "design", None).await;
    let build = add(&db, graph, "build", None).await;
    // Ranked first, though added last.
    create_item(
        &db,
        DEV,
        graph,
        &NewItem {
            after: Some(None),
            ..new_item("first", None)
        },
    )
    .await
    .unwrap();
    assert_eq!(ready(&db, graph).await, ["first", "design", "build"]);

    add_block(&db, DEV, design.id, build.id, None)
        .await
        .unwrap();
    assert_eq!(ready(&db, graph).await, ["first", "design"]);
    // No cycles, through blocks or parts.
    assert!(matches!(
        add_block(&db, DEV, build.id, design.id, None).await,
        Err(WorkError::Conflict(_))
    ));
    let part = add(&db, graph, "part", Some(build.id)).await;
    assert!(matches!(
        add_block(&db, DEV, build.id, part.id, None).await,
        Err(WorkError::Conflict(_))
    ));
    let to_part = ItemMove {
        parent_id: Some(Some(part.id)),
        after: None,
    };
    assert!(matches!(
        move_item(&db, DEV, build.id, &to_part).await,
        Err(WorkError::Conflict(_))
    ));
    // Not across graphs.
    let other = create_graph(&db, "dev", "other").await.unwrap().id;
    let elsewhere = add(&db, other, "elsewhere", None).await;
    assert!(matches!(
        add_block(&db, DEV, design.id, elsewhere.id, None).await,
        Err(WorkError::Invalid(_))
    ));

    // `part` waits on what blocks `build`, its parent; `build` waits on `part`.
    assert_eq!(ready(&db, graph).await, ["first", "design"]);
    move_state(&db, DEV, design.id, State::Done).await.unwrap();
    assert_eq!(ready(&db, graph).await, ["first", "part"]);
    // Moved first among the top level.
    let to_front = ItemMove {
        parent_id: None,
        after: Some(None),
    };
    move_item(
        &db,
        DEV,
        part.id,
        &ItemMove {
            parent_id: Some(None),
            ..to_front
        },
    )
    .await
    .unwrap();
    assert_eq!(ready(&db, graph).await, ["part", "first", "build"]);
    remove_block(&db, DEV, design.id, build.id).await.unwrap();
    let item = super::item(&db, "dev", build.id).await.unwrap().unwrap();
    assert!(item.blocked_by.is_empty());
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn time_blockers_hold_items_until_their_time(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let deploy = add(&db, graph, "deploy", None).await;
    let report = add(&db, graph, "report", None).await;
    let later = add(&db, graph, "later", None).await;
    let week = chrono::Duration::days(7);
    add_block(&db, DEV, deploy.id, report.id, Some(week))
        .await
        .unwrap();
    assert!(matches!(
        add_block(
            &db,
            DEV,
            deploy.id,
            report.id,
            Some(chrono::Duration::seconds(5))
        )
        .await,
        Err(WorkError::Invalid(_))
    ));
    let in_two_days = (Utc::now() + chrono::Duration::days(2))
        .with_nanosecond(0)
        .unwrap();
    block_until(&db, DEV, later.id, Some(in_two_days))
        .await
        .unwrap();
    assert!(matches!(
        block_until(&db, DEV, later.id, Some(Utc::now() - week)).await,
        Err(WorkError::Invalid(_))
    ));
    let held = super::item(&db, "dev", later.id).await.unwrap().unwrap();
    assert_eq!(held.blocked_until, Some(in_two_days));
    assert_eq!(held.waits_until, Some(in_two_days));
    assert_eq!(ready(&db, graph).await, ["deploy"]);

    // Done, the deploy holds the report for a week from then.
    move_state(&db, DEV, deploy.id, State::Done).await.unwrap();
    let report_now = super::item(&db, "dev", report.id).await.unwrap().unwrap();
    assert_eq!(report_now.delays.get(&deploy.id), Some(&week.num_seconds()));
    let done_at = super::item(&db, "dev", deploy.id)
        .await
        .unwrap()
        .unwrap()
        .settled_at
        .unwrap();
    assert_eq!(report_now.waits_until, Some(done_at + week));
    assert!(ready(&db, graph).await.is_empty());

    // Once the time has passed, it's ready without anything else moving.
    sqlx::query("update work_items set settled_at = settled_at - interval '8 days' where id = $1")
        .bind(deploy.id)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(ready(&db, graph).await, ["report"]);

    // Changing a delay, and the date, are undone like any change.
    add_block(&db, DEV, deploy.id, report.id, Some(week * 2))
        .await
        .unwrap();
    assert_eq!(ready(&db, graph).await, Vec::<String>::new());
    let history = item_history(&db, "dev", report.id).await.unwrap().unwrap();
    undo(&db, DEV, history.last().unwrap().id).await.unwrap();
    assert_eq!(ready(&db, graph).await, ["report"]);
    let history = item_history(&db, "dev", later.id).await.unwrap().unwrap();
    let dated = history.iter().find(|e| e.kind == "until").unwrap();
    undo(&db, DEV, dated.id).await.unwrap();
    assert_eq!(ready(&db, graph).await, ["report", "later"]);
    let history = item_history(&db, "dev", later.id).await.unwrap().unwrap();
    undo(&db, DEV, history.last().unwrap().id).await.unwrap();
    assert_eq!(ready(&db, graph).await, ["report"]);

    // Removing a delayed edge and undoing that brings back its delay.
    remove_block(&db, DEV, deploy.id, report.id).await.unwrap();
    let history = item_history(&db, "dev", report.id).await.unwrap().unwrap();
    undo(&db, DEV, history.last().unwrap().id).await.unwrap();
    let report_now = super::item(&db, "dev", report.id).await.unwrap().unwrap();
    assert_eq!(report_now.delays.get(&deploy.id), Some(&week.num_seconds()));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn links_and_parts_move_items(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let epic = add(&db, graph, "epic", None).await;
    let fix = add(&db, graph, "fix", Some(epic.id)).await;
    let docs = add(&db, graph, "docs", Some(epic.id)).await;

    // A completing pull request: open makes it active, merged makes it done.
    let link = add_link(&db, DEV, fix.id, &pull("o/r#1")).await.unwrap();
    assert_eq!(state(&db, fix.id).await, "active");
    assert!(matches!(
        add_link(&db, DEV, fix.id, &pull("o/r#1")).await,
        Err(WorkError::Conflict(_))
    ));
    assert!(matches!(
        add_link(&db, DEV, fix.id, &pull("not a pull request")).await,
        Err(WorkError::Invalid(_))
    ));
    let nobodys = NewLink {
        kind: LinkKind::Session,
        target: Uuid::now_v7().to_string(),
        role: Role::Related,
    };
    assert!(matches!(
        add_link(&db, DEV, fix.id, &nobodys).await,
        Err(WorkError::Invalid(_))
    ));
    // Not done by hand while its link decides; the parent not while a part is open.
    assert!(matches!(
        move_state(&db, DEV, fix.id, State::Done).await,
        Err(WorkError::Conflict(_))
    ));
    assert!(matches!(
        move_state(&db, DEV, epic.id, State::Done).await,
        Err(WorkError::Conflict(_))
    ));
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    assert_eq!(state(&db, fix.id).await, "done");
    assert_eq!(state(&db, epic.id).await, "open");
    // Its last part dropped, the parent is done; a new part opens it again.
    move_state(&db, DEV, docs.id, State::Dropped).await.unwrap();
    assert_eq!(state(&db, epic.id).await, "done");
    let more = add(&db, graph, "more", Some(epic.id)).await;
    assert_eq!(state(&db, epic.id).await, "open");
    move_state(&db, DEV, more.id, State::Done).await.unwrap();
    assert_eq!(state(&db, epic.id).await, "done");

    // A pull request closed unmerged stops counting, rather than finishing the item.
    let retry = add(&db, graph, "retry", None).await;
    let closed = add_link(&db, DEV, retry.id, &pull("o/r#2")).await.unwrap();
    set_link_status(&db, DEV, closed.id, LinkStatus::Abandoned)
        .await
        .unwrap();
    assert_eq!(state(&db, retry.id).await, "open");
    move_state(&db, DEV, retry.id, State::Done).await.unwrap();
    assert_eq!(state(&db, retry.id).await, "done");
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn changes_are_recorded_and_undone_by_their_inverse(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let item = add(&db, graph, "draft", None).await;
    let edit = |title: &str| ItemEdit {
        title: Some(title.into()),
        description: None,
        unattended: None,
    };
    edit_item(&db, DEV, item.id, &edit("better")).await.unwrap();
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    assert_eq!(
        history.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        ["create", "edit"]
    );
    let edited = &history[1];
    assert_eq!(
        edited.before,
        Some(json!({"title": "draft", "description": ""}))
    );
    assert_eq!(edited.actor, "dev");

    let inverse = undo(&db, DEV, edited.id).await.unwrap();
    assert_eq!(inverse.undoes, Some(edited.id));
    assert_eq!(
        super::item(&db, "dev", item.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "draft"
    );
    assert!(matches!(
        undo(&db, DEV, edited.id).await,
        Err(WorkError::Conflict(_))
    ));
    // Undoing the undo redoes it.
    undo(&db, DEV, inverse.id).await.unwrap();
    assert_eq!(
        super::item(&db, "dev", item.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "better"
    );
    // A change that a later one overwrote isn't undone over it.
    edit_item(&db, DEV, item.id, &edit("best")).await.unwrap();
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    let redone = history.iter().rev().nth(1).unwrap();
    assert!(matches!(
        undo(&db, DEV, redone.id).await,
        Err(WorkError::Conflict(_))
    ));

    // Edges and links come back as they were.
    let other = add(&db, graph, "other", None).await;
    add_block(&db, DEV, other.id, item.id, None).await.unwrap();
    remove_block(&db, DEV, other.id, item.id).await.unwrap();
    let link = add_link(&db, DEV, item.id, &pull("o/r#3")).await.unwrap();
    remove_link(&db, DEV, link.id).await.unwrap();
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    for kind in ["unblock", "unlink"] {
        let event = history.iter().find(|e| e.kind == kind).unwrap();
        undo(&db, DEV, event.id).await.unwrap();
    }
    let restored = super::item(&db, "dev", item.id).await.unwrap().unwrap();
    assert_eq!(restored.blocked_by, [other.id]);
    assert_eq!(restored.links, [link]);
    assert_eq!(restored.state, "active");
    // The blocker's history shows the edge too.
    let blocker = item_history(&db, "dev", other.id).await.unwrap().unwrap();
    assert!(blocker.iter().any(|e| e.kind == "block"));

    // The rules' own changes aren't undone; the link that caused them is what to change.
    let automatic = item_history(&db, "dev", item.id)
        .await
        .unwrap()
        .unwrap()
        .into_iter()
        .find(|e| e.automatic)
        .unwrap();
    assert!(matches!(
        undo(&db, DEV, automatic.id).await,
        Err(WorkError::Conflict(_))
    ));

    // Undoing a creation drops the item and keeps its history.
    let created = item_history(&db, "dev", other.id).await.unwrap().unwrap()[0].clone();
    undo(&db, DEV, created.id).await.unwrap();
    assert_eq!(state(&db, other.id).await, "dropped");
    // Someone else can't undo the owner's changes.
    let eve = Actor {
        user: "eve",
        session: None,
    };
    assert!(matches!(
        undo(&db, eve, created.id).await,
        Err(WorkError::NotFound)
    ));
    assert!(
        graph_history(&db, "dev", graph)
            .await
            .unwrap()
            .unwrap()
            .len()
            > 10
    );
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn what_the_rules_finished_reopens_when_its_cause_goes(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let fix = add(&db, graph, "fix", None).await;
    let finish = |link: Uuid| set_link_status(&db, DEV, link, LinkStatus::Finished);

    // Its completing link removed, or abandoned.
    let link = add_link(&db, DEV, fix.id, &pull("o/r#1")).await.unwrap();
    finish(link.id).await.unwrap();
    assert_eq!(state(&db, fix.id).await, "done");
    remove_link(&db, DEV, link.id).await.unwrap();
    assert_eq!(state(&db, fix.id).await, "open");
    let link = add_link(&db, DEV, fix.id, &pull("o/r#2")).await.unwrap();
    finish(link.id).await.unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Abandoned)
        .await
        .unwrap();
    assert_eq!(state(&db, fix.id).await, "open");

    // Its last part moved away.
    let epic = add(&db, graph, "epic", None).await;
    let part = add(&db, graph, "part", Some(epic.id)).await;
    move_state(&db, DEV, part.id, State::Done).await.unwrap();
    assert_eq!(state(&db, epic.id).await, "done");
    let out = ItemMove {
        parent_id: Some(None),
        after: None,
    };
    move_item(&db, DEV, part.id, &out).await.unwrap();
    assert_eq!(state(&db, epic.id).await, "open");

    // Done by hand, with nothing linked, it stays done.
    move_state(&db, DEV, epic.id, State::Done).await.unwrap();
    let related = NewLink {
        role: Role::Related,
        ..pull("o/r#3")
    };
    let link = add_link(&db, DEV, epic.id, &related).await.unwrap();
    remove_link(&db, DEV, link.id).await.unwrap();
    assert_eq!(state(&db, epic.id).await, "done");

    // A part can't block what it's part of: it waits on what blocks its parent.
    let child = add(&db, graph, "child", Some(fix.id)).await;
    assert!(matches!(
        add_block(&db, DEV, child.id, fix.id, None).await,
        Err(WorkError::Conflict(_))
    ));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_link_whose_status_changed_isnt_unmade_over_it(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let item = add(&db, graph, "item", None).await;
    let link = add_link(&db, DEV, item.id, &pull("o/r#1")).await.unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    let linked = history.iter().find(|e| e.kind == "link").unwrap();
    assert!(matches!(
        undo(&db, DEV, linked.id).await,
        Err(WorkError::Conflict(_))
    ));
    // Undoing the status change first, then the link, works.
    let changed = history.iter().find(|e| e.kind == "link_status").unwrap();
    undo(&db, DEV, changed.id).await.unwrap();
    undo(&db, DEV, linked.id).await.unwrap();
    assert!(
        super::item(&db, "dev", item.id)
            .await
            .unwrap()
            .unwrap()
            .links
            .is_empty()
    );
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_state_an_undo_restores_still_follows_its_cause(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let item = add(&db, graph, "item", None).await;
    let link = add_link(&db, DEV, item.id, &pull("o/r#1")).await.unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    assert_eq!(state(&db, item.id).await, "done");
    move_state(&db, DEV, item.id, State::Dropped).await.unwrap();
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    undo(&db, DEV, history.last().unwrap().id).await.unwrap();
    assert_eq!(state(&db, item.id).await, "done");
    // Done by its link again, so it reopens when the link goes.
    remove_link(&db, DEV, link.id).await.unwrap();
    assert_eq!(state(&db, item.id).await, "open");
}

async fn session(db: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sloppod_db::db::insert_session(
        db,
        sloppod_db::db::NewSessionRow {
            id,
            owner: "dev",
            title: "test",
            custom_title: false,
            pending_prompt: "",
            agent: "claude-code",
            kind: sloppod_protocol::api::SessionKind::Work,
            review: sloppod_protocol::api::ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &[],
        },
    )
    .await
    .unwrap();
    id
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_session_started_for_an_item_claims_it_once(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let fix = add(&db, graph, "fix", None).await;
    let (first, second) = (session(&db).await, session(&db).await);

    let link = claim(&db, DEV, fix.id, first).await.unwrap();
    assert_eq!(
        (link.kind.as_str(), link.role.as_str()),
        ("session", "completes")
    );
    assert_eq!(state(&db, fix.id).await, "active");
    assert!(ready(&db, graph).await.is_empty());
    // Claimed, it can't be claimed again, by another session or this one.
    for session in [second, first] {
        assert!(matches!(
            claim(&db, DEV, fix.id, session).await,
            Err(WorkError::Conflict(_))
        ));
    }
    // Nor someone else's item.
    let theirs = create_graph(&db, "other", "g").await.unwrap().id;
    let theirs = create_item(
        &db,
        Actor {
            user: "other",
            session: None,
        },
        theirs,
        &new_item("theirs", None),
    )
    .await
    .unwrap();
    assert!(matches!(
        claim(&db, DEV, theirs.id, second).await,
        Err(WorkError::NotFound)
    ));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_changed_description_clears_the_unattended_mark(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let item = add(&db, graph, "fix", None).await;
    assert!(!item.unattended);
    let marked = mark_as_described(&db, DEV, item.id, "").await.unwrap();
    assert!(marked.unattended);
    let edit = |title: Option<&str>, description: Option<&str>, unattended| ItemEdit {
        title: title.map(Into::into),
        description: description.map(Into::into),
        unattended,
    };
    // A new title leaves it; a new description clears it, unless the same edit marks it again.
    let renamed = edit_item(&db, DEV, item.id, &edit(Some("fix it"), None, None))
        .await
        .unwrap();
    assert!(renamed.unattended);
    let described = edit_item(
        &db,
        DEV,
        item.id,
        &edit(None, Some("done is green CI"), Some(true)),
    )
    .await
    .unwrap();
    assert!(described.unattended);
    let asked = edit_item(&db, DEV, item.id, &edit(None, Some("which API?"), None))
        .await
        .unwrap();
    assert!(!asked.unattended);
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    assert_eq!(
        history.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        ["create", "unattended", "edit", "edit", "edit", "unattended"]
    );

    // Undoing the clear marks it again; undoing an edit that changes the description clears it.
    let cleared = history.last().unwrap();
    undo(&db, DEV, cleared.id).await.unwrap();
    assert!(
        super::item(&db, "dev", item.id)
            .await
            .unwrap()
            .unwrap()
            .unattended
    );
    let question = &history[4];
    undo(&db, DEV, question.id).await.unwrap();
    let back = super::item(&db, "dev", item.id).await.unwrap().unwrap();
    assert_eq!(back.description, "done is green CI");
    assert!(!back.unattended);
}

fn wrapping(session: Uuid, note: &str) -> WrapUp {
    WrapUp {
        note: note.into(),
        session_id: session,
        repo: Some("bo0tzz/sloppod".into()),
        branch: Some("sloppod/0123abcd".into()),
        run_id: None,
        at: chrono::Utc::now(),
    }
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_wrapped_up_item_is_handed_back_with_its_note_and_mark(db: PgPool) {
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;
    let item = add(&db, graph, "fix", None).await;
    mark_as_described(&db, DEV, item.id, "").await.unwrap();
    let (first, second) = (session(&db).await, session(&db).await);
    let as_first = Actor {
        user: "dev",
        session: Some(first),
    };

    // Only the session linked to it wraps it up, with a note.
    assert!(matches!(
        wrap_up(&db, as_first, item.id, &wrapping(first, "half done")).await,
        Err(WorkError::Conflict(_))
    ));
    claim(&db, DEV, item.id, first).await.unwrap();
    assert!(matches!(
        wrap_up(&db, as_first, item.id, &wrapping(first, " ")).await,
        Err(WorkError::Invalid(_))
    ));
    let wrapped = wrap_up(&db, as_first, item.id, &wrapping(first, " half done "))
        .await
        .unwrap();
    // Unlinked and back on the frontier, its mark and description as they were.
    assert!(wrapped.links.is_empty());
    assert_eq!(wrapped.state, "open");
    assert!(wrapped.unattended);
    let note = wrapped.wrap_up().unwrap();
    assert_eq!(
        (note.note.as_str(), note.session_id, note.branch.as_deref()),
        ("half done", first, Some("sloppod/0123abcd"))
    );
    assert_eq!(ready(&db, graph).await, ["fix"]);

    // Undone, the link is back and the wrap-up gone; undone again, it's wrapped up again.
    let history = item_history(&db, "dev", item.id).await.unwrap().unwrap();
    let wrap = history.iter().rfind(|e| e.kind == "wrap_up").unwrap();
    let inverse = undo(&db, DEV, wrap.id).await.unwrap();
    let back = super::item(&db, "dev", item.id).await.unwrap().unwrap();
    assert!(back.wrapped_up.is_none());
    assert_eq!(back.state, "active");
    assert_eq!(back.links[0].target, first.to_string());
    undo(&db, DEV, inverse.id).await.unwrap();
    let again = super::item(&db, "dev", item.id).await.unwrap().unwrap();
    assert_eq!(again.wrap_up().map(|w| w.note.as_str()), Some("half done"));
    assert!(again.links.is_empty());

    // Another session linking it clears the wrap-up, and so does its being done.
    claim(&db, DEV, item.id, second).await.unwrap();
    assert!(
        super::item(&db, "dev", item.id)
            .await
            .unwrap()
            .unwrap()
            .wrapped_up
            .is_none()
    );
    let as_second = Actor {
        user: "dev",
        session: Some(second),
    };
    wrap_up(&db, as_second, item.id, &wrapping(second, "nearly"))
        .await
        .unwrap();
    let done = move_state(&db, DEV, item.id, State::Done).await.unwrap();
    assert!(done.wrapped_up.is_none());
    assert!(done.unattended);
}

/// After a rollback, the previous release reads items a newer one wrote (docs/deploy.md, "Rolling back"): it doesn't
/// settle one whose state or links it doesn't know, which would overwrite the state that release set.
#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn items_a_newer_release_wrote_are_left_as_they_are(db: PgPool) {
    // What a newer release's migration would do to write values this one doesn't know.
    sqlx::raw_sql(
        "alter table work_items drop constraint work_items_state_check; \
         alter table work_links drop constraint work_links_kind_check",
    )
    .execute(&db)
    .await
    .unwrap();
    let graph = create_graph(&db, "dev", "g").await.unwrap().id;

    // A state it doesn't know: its completing pull request merging doesn't make it done.
    let paused = add(&db, graph, "paused", None).await;
    let link = add_link(&db, DEV, paused.id, &pull("o/r#1")).await.unwrap();
    sqlx::query("update work_items set state = 'paused' where id = $1")
        .bind(paused.id)
        .execute(&db)
        .await
        .unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    assert_eq!(state(&db, paused.id).await, "paused");

    // A link of a kind it doesn't know, which keeps the item active in the newer release: its other completing link
    // merging doesn't make it done either.
    let linked = add(&db, graph, "linked", None).await;
    let link = add_link(&db, DEV, linked.id, &pull("o/r#2")).await.unwrap();
    assert_eq!(state(&db, linked.id).await, "active");
    sqlx::query(
        "insert into work_links (id, item_id, kind, target, role, status) \
         values ($1, $2, 'merge_request', 'o/r!3', 'completes', 'open')",
    )
    .bind(Uuid::now_v7())
    .bind(linked.id)
    .execute(&db)
    .await
    .unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    assert_eq!(state(&db, linked.id).await, "active");

    // The graph still reads, and the items this release knows still settle.
    let known = add(&db, graph, "known", None).await;
    let link = add_link(&db, DEV, known.id, &pull("o/r#4")).await.unwrap();
    set_link_status(&db, DEV, link.id, LinkStatus::Finished)
        .await
        .unwrap();
    assert_eq!(state(&db, known.id).await, "done");
    assert!(graph_items(&db, "dev", graph).await.unwrap().is_some());
}
