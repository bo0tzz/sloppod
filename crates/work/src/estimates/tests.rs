use chrono::Duration;

use super::*;
use crate::rules::{LinkKind, Role};
use crate::{Actor, NewItem, NewLink};

const DEV: Actor = Actor {
    user: "dev",
    session: None,
};

async fn item(
    db: &PgPool,
    graph: Uuid,
    parent: Option<Uuid>,
    title: &str,
    description: &str,
) -> Uuid {
    let new = NewItem {
        title: title.into(),
        description: description.into(),
        parent_id: parent,
        after: None,
    };
    crate::create_item(db, DEV, graph, &new).await.unwrap().id
}

/// Makes `item` done, at `dollars`, by a session of its own that spent them.
async fn costed(db: &PgPool, item: Uuid, dollars: f64) {
    let session = sloppod_db::test_util::session(db, "dev").await;
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::add_link(db, DEV, item, &new).await.unwrap();
    sqlx::query(
        "update sessions set phase = 'parked', active_at = now() - interval '1 hour' where id = $1",
    )
    .bind(session)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("insert into session_spend (session_id, dollars, read_to, whole) values ($1, $2, now(), true)")
        .bind(session)
        .bind(dollars)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("update work_items set state = 'done' where id = $1")
        .bind(item)
        .execute(db)
        .await
        .unwrap();
    // Its work's start noted, as the costs pass does once its session is linked, with no estimate.
    sqlx::query("insert into work_item_costs (item_id) values ($1) on conflict do nothing")
        .bind(item)
        .execute(db)
        .await
        .unwrap();
}

fn plain(id: Uuid, parent: Option<Uuid>, title: &str, description: &str) -> Item {
    Item {
        id,
        graph_id: Uuid::nil(),
        parent_id: parent,
        title: title.into(),
        description: description.into(),
        state: "open".into(),
        rank: 0.0,
        unattended: false,
        wrapped_up: None,
        blocked_until: None,
        settled_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        links: Vec::new(),
        blocks: Vec::new(),
        blocked_by: Vec::new(),
        delays: Default::default(),
        waits_until: None,
        waits_only_until: None,
    }
}

#[test]
fn anchors_are_the_closest_in_text_under_the_ancestor_then_others_across_the_range_of_costs() {
    // A part with twelve costed items, two of them about the same thing as the item, and twenty costed items elsewhere
    // at costs from cents to hundreds of dollars.
    let part = Uuid::now_v7();
    let item = Uuid::now_v7();
    let mut items = vec![
        plain(part, None, "Telemetry", ""),
        plain(
            item,
            Some(part),
            "Export spend per session",
            "Read the cost counter by session.",
        ),
    ];
    let mut actual = HashMap::new();
    let under: Vec<Uuid> = (0..12).map(|_| Uuid::now_v7()).collect();
    for (n, id) in under.iter().enumerate() {
        let (title, description) = match n {
            3 => (
                "Read spend per session",
                "The cost counter, read by session once it's quiet.",
            ),
            7 => (
                "Cost counter by session",
                "Export the counter of spend with the session's id.",
            ),
            _ => (
                "Something else",
                "Unrelated words about dashboards and alerts.",
            ),
        };
        items.push(plain(*id, Some(part), title, description));
        actual.insert(*id, 4.0 + n as f64);
    }
    let elsewhere: Vec<Uuid> = (0..20).map(|_| Uuid::now_v7()).collect();
    for (n, id) in elsewhere.iter().enumerate() {
        items.push(plain(*id, None, "Elsewhere", "Other work."));
        actual.insert(*id, 0.25 * 2f64.powi(n as i32 / 2));
    }
    let costs = Costs::new(items.iter().map(|i| (i.id, i.parent_id)), actual);
    let anchors = Anchors::new(&costs, &items);

    let (similar, scale) = anchors.anchors(item);
    assert_eq!(similar.len(), SIMILAR);
    let similar_ids: HashSet<Uuid> = similar.iter().map(|(id, _)| *id).collect();
    assert!(similar_ids.contains(&under[3]) && similar_ids.contains(&under[7]));
    assert!(similar_ids.iter().all(|id| under.contains(id)));
    assert_eq!(scale.len(), SCALE);
    assert!(
        scale
            .iter()
            .all(|(id, _)| !similar_ids.contains(id) && *id != item)
    );
    // One from each doubling of dollars: under $1, $1–2, … and $64 and over.
    let bins: HashSet<usize> = scale.iter().map(|(_, cost)| bin(*cost)).collect();
    assert_eq!(bins.len(), SCALE);

    let prompt = anchors.prompt(&items[1]);
    assert!(prompt.contains("Title: Export spend per session\nIn: Telemetry\n"));
    assert!(prompt.contains("- \"Read spend per session\" (in: Telemetry): The cost counter, read by session once it's quiet. — cost $7.00\n"));
    assert!(prompt.contains("Other finished items in the graph, for scale:\n"));
    assert!(prompt.ends_with("as {\"estimate_usd\": <number>}."));

    // Another item elsewhere getting its cost doesn't change which anchors are chosen for scale: they're the oldest
    // of their bins.
    let newer = Uuid::now_v7();
    items.push(plain(newer, None, "Newer", ""));
    let mut actual: HashMap<Uuid, f64> = items
        .iter()
        .filter_map(|i| Some((i.id, costs.actual(i.id)?)))
        .collect();
    actual.insert(newer, 3.0);
    let again = Costs::new(items.iter().map(|i| (i.id, i.parent_id)), actual);
    assert_eq!(Anchors::new(&again, &items).anchors(item).1, scale);
}

#[test]
fn reads_the_figure_from_the_reply() {
    assert_eq!(answer(&serde_json::json!({"estimate_usd": 4.5})), Some(4.5));
    assert_eq!(answer(&serde_json::json!({"estimate_usd": 0})), None);
    assert_eq!(answer(&serde_json::json!({"estimate_usd": "4"})), None);
    assert_eq!(answer(&serde_json::json!({})), None);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn items_are_estimated_once_and_again_only_when_what_theyd_be_asked_changes(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let mut done = Vec::new();
    for n in 0..12 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 1.0 + n as f64).await;
        done.push(id);
    }
    let open = item(&db, graph, None, "open", "to do").await;
    let now = Utc::now();
    // Ranked the other way round from when they were made: the newest still go first.
    sqlx::query("update work_items set rank = -rank where graph_id = $1")
        .bind(graph)
        .execute(&db)
        .await
        .unwrap();

    // The done items first, newest first, for the correction factor; then the open one.
    let due = super::due(&db, now, 100, None).await.unwrap();
    assert_eq!(due.len(), 13);
    assert!(due[..12].iter().all(|a| a.done && a.owner == "dev"));
    assert_eq!(due[0].item, done[11]);
    assert_eq!((due[12].item, due[12].done), (open, false));
    assert_eq!(super::due(&db, now, 2, None).await.unwrap().len(), 2);

    // Taken on once within the hour, by whichever replica gets there first.
    assert!(claim(&db, open, now).await.unwrap());
    assert!(!claim(&db, open, now + Duration::minutes(5)).await.unwrap());
    let asked = &due[12];
    keep(&db, asked, 6.0).await.unwrap();
    assert!(
        super::due(&db, now + Duration::hours(2), 100, None)
            .await
            .unwrap()
            .iter()
            .all(|a| a.item != open)
    );

    // Its description changes: it's asked again, but not within the hour.
    sqlx::query("update work_items set description = 'to do, and more' where id = $1")
        .bind(open)
        .execute(&db)
        .await
        .unwrap();
    let in_a_while = super::due(&db, now + Duration::minutes(30), 100, None)
        .await
        .unwrap();
    assert!(in_a_while.iter().all(|a| a.item != open));
    let later = super::due(&db, now + Duration::hours(2), 100, None)
        .await
        .unwrap();
    let again = later.iter().find(|a| a.item == open).unwrap();
    assert_ne!(again.hash, asked.hash);
    assert!(again.prompt.contains("to do, and more"));

    // Once the done items have estimates, they're compared with their costs: the model guessed twice what each cost.
    for (n, id) in done.iter().enumerate() {
        let ask = due.iter().find(|a| a.item == *id).unwrap();
        assert!(claim(&db, *id, now).await.unwrap());
        keep(&db, ask, 2.0 * (1.0 + n as f64)).await.unwrap();
    }
    let costs = costs::load(&db, graph).await.unwrap();
    assert_eq!(costs.judged(), (12, 0));
    assert_eq!(costs.factor(None), Some(0.5));
    let estimate = costs.estimate(open).unwrap();
    assert_eq!(estimate.graph_usd, 6.5);
    assert_eq!(estimate.model_usd, Some(3.0));
    assert!((estimate.usd - (6.5f64 * 3.0).sqrt()).abs() < 1e-9);
    // Asking again fails: the graph's estimate stands alone, not the answer to what was asked before.
    failed(&db, again).await.unwrap();
    let estimate = costs::load(&db, graph)
        .await
        .unwrap()
        .estimate(open)
        .unwrap();
    assert_eq!((estimate.usd, estimate.model_usd), (6.5, None));
    // No more done items are asked about while they have estimates.
    assert!(
        super::due(&db, now + Duration::hours(2), 100, None)
            .await
            .unwrap()
            .iter()
            .all(|a| !a.done)
    );
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn an_item_keeps_the_combined_estimate_and_the_models_when_its_work_starts(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    for n in 0..10 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 4.0).await;
        // Backfilled at twice its cost.
        assert!(claim(&db, id, now).await.unwrap());
        sqlx::query(
            "update work_item_estimates set usd = 8, hash = 'h', done = true where item_id = $1",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    }
    let open = item(&db, graph, None, "open", "to do").await;
    assert!(claim(&db, open, now).await.unwrap());
    keep(&db, &asking(open), 16.0).await.unwrap();
    let session = sloppod_db::test_util::session(&db, "dev").await;
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::add_link(&db, DEV, open, &new).await.unwrap();
    let late = item(&db, graph, None, "late", "to do").await;
    // Two more, each asked about before its first session is linked, whose answers come back after: neither answer is
    // the estimate its work started with. One had an estimate from before, which stays the one it started with.
    let refreshed = item(&db, graph, None, "refreshed", "to do").await;
    assert!(
        claim(&db, refreshed, now - Duration::hours(2))
            .await
            .unwrap()
    );
    keep(&db, &asking(refreshed), 12.0).await.unwrap();
    let mut asked = Vec::new();
    for item in [late, refreshed] {
        assert!(claim(&db, item, now).await.unwrap());
        asked.push(asking(item));
    }
    // One whose estimate was withdrawn before its work started, when asking again failed: it starts with none.
    let withdrawn = item(&db, graph, None, "withdrawn", "to do").await;
    assert!(
        claim(&db, withdrawn, now - Duration::hours(2))
            .await
            .unwrap()
    );
    keep(&db, &asking(withdrawn), 10.0).await.unwrap();
    failed(&db, &asking(withdrawn)).await.unwrap();
    asked.push(asking(withdrawn));
    for item in [late, refreshed, withdrawn] {
        let session = sloppod_db::test_util::session(&db, "dev").await;
        let new = NewLink {
            kind: LinkKind::Session,
            target: session.to_string(),
            role: Role::Related,
        };
        crate::add_link(&db, DEV, item, &new).await.unwrap();
    }
    for ask in &asked {
        keep(&db, ask, 16.0).await.unwrap();
    }
    costs::note_started(&db, now - Duration::hours(1))
        .await
        .unwrap();

    let (started, model): (Option<f64>, Option<f64>) = sqlx::query_as(
        "select started_usd, started_model_usd from work_item_costs where item_id = $1",
    )
    .bind(open)
    .fetch_one(&db)
    .await
    .unwrap();
    // The graph's $4 and the model's $16 corrected by a half to $8: about $5.66.
    assert!((started.unwrap() - (4.0f64 * 8.0).sqrt()).abs() < 1e-9);
    assert_eq!(model, Some(16.0));
    // The late one started with the graph's alone.
    assert_eq!(started_with(&db, late).await, (Some(4.0), None));
    assert_eq!(started_with(&db, withdrawn).await, (Some(4.0), None));
    // $12 corrected by a half to $6, with the graph's $4.
    let (started, model) = started_with(&db, refreshed).await;
    assert!((started.unwrap() - (4.0f64 * 6.0).sqrt()).abs() < 1e-9);
    assert_eq!(model, Some(12.0));
    // What it shows now is the answer that came since.
    assert_eq!(
        costs::load(&db, graph).await.unwrap().model(refreshed),
        Some(16.0)
    );
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn an_item_starts_with_the_estimate_it_showed_though_the_factor_came_after(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    let mut done = Vec::new();
    for n in 0..10 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 4.0).await;
        assert!(claim(&db, id, now).await.unwrap());
        done.push(id);
    }
    let backfill = |item| Ask {
        done: true,
        ..asking(item)
    };
    for id in &done[..9] {
        keep(&db, &backfill(*id), 8.0).await.unwrap();
    }
    let open = item(&db, graph, None, "open", "to do").await;
    assert!(claim(&db, open, now).await.unwrap());
    keep(&db, &asking(open), 16.0).await.unwrap();
    let session = sloppod_db::test_util::session(&db, "dev").await;
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::add_link(&db, DEV, open, &new).await.unwrap();
    // The tenth answer, which gives a factor, comes back after the link and before the pass that notes it.
    keep(&db, &backfill(done[9]), 8.0).await.unwrap();
    assert!(
        costs::load(&db, graph)
            .await
            .unwrap()
            .factor(Some(open))
            .is_some()
    );
    costs::note_started(&db, now - Duration::hours(1))
        .await
        .unwrap();

    // When it was linked, nine weren't enough for a factor, so it showed the graph's $4.
    assert_eq!(started_with(&db, open).await, (Some(4.0), Some(16.0)));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn an_item_starts_with_the_estimate_it_showed_though_a_cost_came_after(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    let backfill = |item| Ask {
        done: true,
        ..asking(item)
    };
    let mut done = Vec::new();
    for n in 0..10 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        if n < 9 {
            costed(&db, id, 4.0).await;
        }
        assert!(claim(&db, id, now).await.unwrap());
        keep(&db, &backfill(id), 8.0).await.unwrap();
        done.push(id);
    }
    // Enough costed for the graph's estimate when it's linked, without one of the model's.
    let other = item(&db, graph, None, "done 10", "work").await;
    costed(&db, other, 4.0).await;
    let open = item(&db, graph, None, "open", "to do").await;
    assert!(claim(&db, open, now).await.unwrap());
    keep(&db, &asking(open), 16.0).await.unwrap();
    let session = sloppod_db::test_util::session(&db, "dev").await;
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::add_link(&db, DEV, open, &new).await.unwrap();
    // The tenth's cost, which gives a factor, comes after the link and before the pass that notes starts.
    costed(&db, done[9], 4.0).await;
    assert!(
        costs::load(&db, graph)
            .await
            .unwrap()
            .factor(Some(open))
            .is_some()
    );
    costs::note_started(&db, now - Duration::hours(1))
        .await
        .unwrap();

    assert_eq!(started_with(&db, open).await, (Some(4.0), Some(16.0)));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn an_item_deleted_once_chosen_isnt_claimed_and_the_others_are(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    let (one, two) = (
        item(&db, graph, None, "one", "to do").await,
        item(&db, graph, None, "two", "to do").await,
    );
    assert!(claim(&db, one, now).await.unwrap());
    sqlx::query("delete from work_items where id = $1")
        .bind(two)
        .execute(&db)
        .await
        .unwrap();
    assert!(!claim(&db, two, now).await.unwrap());
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn the_starting_estimate_is_what_the_linking_transaction_saw(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    let backfill = |item| Ask {
        done: true,
        ..asking(item)
    };
    let mut done = Vec::new();
    for n in 0..10 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        if n < 9 {
            costed(&db, id, 4.0).await;
        }
        assert!(claim(&db, id, now).await.unwrap());
        keep(&db, &backfill(id), 8.0).await.unwrap();
        done.push(id);
    }
    let other = item(&db, graph, None, "done 10", "work").await;
    costed(&db, other, 4.0).await;
    let open = item(&db, graph, None, "open", "to do").await;
    assert!(claim(&db, open, now).await.unwrap());
    keep(&db, &asking(open), 16.0).await.unwrap();
    let session = sloppod_db::test_util::session(&db, "dev").await;
    // What it shows is read before the link's transaction, and while the link is made the tenth's cost and a fresh
    // answer land.
    let started = costs::starting(&db, open).await.unwrap().unwrap();
    costed(&db, done[9], 4.0).await;
    keep(&db, &asking(open), 32.0).await.unwrap();
    let mut tx = db.begin().await.unwrap();
    sqlx::query(
        "insert into work_links (id, item_id, kind, target, role) values ($1, $2, 'session', $3, 'related')",
    )
    .bind(Uuid::now_v7())
    .bind(open)
    .bind(session.to_string())
    .execute(&mut *tx)
    .await
    .unwrap();
    costs::note_start(&mut tx, open, started).await.unwrap();
    tx.commit().await.unwrap();
    costs::note_started(&db, now - Duration::hours(1))
        .await
        .unwrap();

    assert_eq!(started_with(&db, open).await, (Some(4.0), Some(16.0)));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn the_starting_estimate_is_from_before_the_link_splits_a_sessions_spend(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let mut last = Uuid::nil();
    for n in 1..=11 {
        last = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, last, n as f64).await;
    }
    // The open item's first session is the one that did the $11 item, whose spend it now shares.
    let session: Uuid =
        sqlx::query_scalar("select session_id from work_session_items where item_id = $1")
            .bind(last)
            .fetch_one(&db)
            .await
            .unwrap();
    let open = item(&db, graph, None, "open", "to do").await;
    assert_eq!(
        costs::load(&db, graph)
            .await
            .unwrap()
            .estimate(open)
            .unwrap()
            .usd,
        6.0
    );
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::add_link(&db, DEV, open, &new).await.unwrap();
    assert_eq!(
        costs::load(&db, graph)
            .await
            .unwrap()
            .estimate(open)
            .unwrap()
            .usd,
        5.5
    );

    assert_eq!(started_with(&db, open).await, (Some(6.0), None));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_vector_without_a_direction_is_kept_as_refused_and_the_others_go_on(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let nowhere = item(&db, graph, None, "Points nowhere", "").await;
    costed(&db, nowhere, 4.0).await;
    for n in 0..11 {
        let id = item(&db, graph, None, &format!("done {n}"), "").await;
        costed(&db, id, 4.0).await;
    }
    let meanings = Meanings::new();
    assert_eq!(
        embed(&db, &meanings.endpoint(2), 100, Duration::minutes(1))
            .await
            .unwrap(),
        12
    );
    let (empty, full): (i64, i64) = sqlx::query_as(
        "select count(*) filter (where cardinality(vector) = 0), \
           count(*) filter (where cardinality(vector) = 2) from work_item_embeddings",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((empty, full), (1, 11));
    // Not sent again within the day.
    let before = meanings.sent.load(std::sync::atomic::Ordering::Relaxed);
    a_minute_passes(&db).await;
    embed(&db, &meanings.endpoint(2), 100, Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(
        meanings.sent.load(std::sync::atomic::Ordering::Relaxed),
        before
    );
}

async fn started_with(db: &PgPool, item: Uuid) -> (Option<f64>, Option<f64>) {
    sqlx::query_as("select started_usd, started_model_usd from work_item_costs where item_id = $1")
        .bind(item)
        .fetch_one(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn once_ten_items_had_an_estimate_before_their_work_started_done_ones_arent_asked_about(
    db: PgPool,
) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let mut done = Vec::new();
    for n in 0..12 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 4.0).await;
        done.push(id);
    }
    let now = Utc::now();
    for id in &done[..9] {
        sqlx::query(
            "update work_item_costs set started_usd = 4, started_model_usd = 8 where item_id = $1",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    }
    // Nine: the other three are still asked about.
    let due = super::due(&db, now, 100, None).await.unwrap();
    assert_eq!(due.iter().filter(|a| a.done).count(), 3);
    sqlx::query(
        "update work_item_costs set started_usd = 4, started_model_usd = 8 where item_id = $1",
    )
    .bind(done[9])
    .execute(&db)
    .await
    .unwrap();
    assert!(
        super::due(&db, now, 100, None)
            .await
            .unwrap()
            .iter()
            .all(|a| !a.done)
    );
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn replicas_ask_about_no_more_items_a_minute_between_them_than_one_would(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    for n in 0..12 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 4.0).await;
    }
    let minute = Duration::minutes(1);
    let first = take(&db, 3, minute, None).await.unwrap();
    assert_eq!(first.len(), 3);
    // Another replica, within the minute, has no room left; a minute on, there is.
    assert!(take(&db, 3, minute, None).await.unwrap().is_empty());
    a_minute_passes(&db).await;
    let next = take(&db, 3, minute, None).await.unwrap();
    assert_eq!(next.len(), 3);
    assert!(next.iter().all(|a| first.iter().all(|f| f.item != a.item)));
}

#[test]
fn the_same_graph_gives_the_same_prompt_each_time() {
    // Candidates that tie on their text, more than there's room for.
    let part = Uuid::now_v7();
    let item = Uuid::now_v7();
    let mut items = vec![
        plain(part, None, "Part", ""),
        plain(
            item,
            Some(part),
            "Alpha beta gamma delta",
            "epsilon zeta eta theta",
        ),
    ];
    let mut actual = HashMap::new();
    for n in 0..30 {
        let id = Uuid::now_v7();
        items.push(plain(
            id,
            Some(part),
            "Alpha beta gamma delta",
            &format!("epsilon zeta eta theta iota {n}"),
        ));
        actual.insert(id, 1.0 + n as f64);
    }
    let costs = Costs::new(items.iter().map(|i| (i.id, i.parent_id)), actual);
    let prompt = Anchors::new(&costs, &items).prompt(&items[1]);
    for _ in 0..20 {
        assert_eq!(Anchors::new(&costs, &items).prompt(&items[1]), prompt);
    }
}

/// Puts what's about logging in on one axis and everything else on another, in vectors of `size`, refuses texts that
/// ask it to (and any call with one of them), and counts its calls.
struct Meanings {
    size: std::sync::atomic::AtomicUsize,
    calls: std::sync::Mutex<usize>,
    /// How many texts it was sent, refused ones included.
    sent: std::sync::atomic::AtomicUsize,
    refusing: std::sync::atomic::AtomicBool,
}

impl Meanings {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            size: 2.into(),
            calls: Default::default(),
            sent: 0.into(),
            refusing: true.into(),
        })
    }

    fn endpoint(self: &std::sync::Arc<Self>, dimensions: usize) -> Embeddings {
        Embeddings {
            embedder: self.clone(),
            model: "m".into(),
            dimensions,
        }
    }
}

#[async_trait::async_trait]
impl Embedder for Meanings {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        *self.calls.lock().unwrap() += 1;
        self.sent
            .fetch_add(texts.len(), std::sync::atomic::Ordering::Relaxed);
        if self.refusing.load(std::sync::atomic::Ordering::Relaxed)
            && texts.iter().any(|text| text.contains("refuse"))
        {
            return Err(Refused("too long".into()).into());
        }
        let size = self.size.load(std::sync::atomic::Ordering::Relaxed);
        Ok(texts
            .iter()
            .map(|text| {
                let text = text.to_lowercase();
                let mut vector = vec![0.0; size];
                if text.contains("nowhere") {
                    return vector;
                }
                vector[usize::from(!(text.contains("log") || text.contains("auth")))] = 1.0;
                vector
            })
            .collect())
    }
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn with_an_embeddings_endpoint_the_closest_anchors_are_those_closest_in_meaning(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let part = item(&db, graph, None, "Part", "").await;
    // Ten that share the item's words, and two that share its meaning and none of its words.
    for n in 0..10 {
        let id = item(
            &db,
            graph,
            Some(part),
            &format!("Make the page work again {n}"),
            "",
        )
        .await;
        costed(&db, id, 4.0).await;
    }
    for n in 0..2 {
        let id = item(
            &db,
            graph,
            Some(part),
            &format!("Authentication {n}"),
            "Session tokens expire.",
        )
        .await;
        costed(&db, id, 8.0).await;
    }
    let open = item(&db, graph, Some(part), "Make logging in work again", "").await;
    let now = Utc::now();
    let minute = Duration::minutes(1);
    // The anchors chosen as the closest, before those for scale.
    let closest = |due: Vec<Ask>| {
        let prompt = due.into_iter().find(|a| a.item == open).unwrap().prompt;
        prompt
            .split("Other finished items")
            .next()
            .unwrap()
            .to_owned()
    };

    // Without embeddings, by the words they share.
    assert!(!closest(super::due(&db, now, 100, None).await.unwrap()).contains("Authentication"));

    let meanings = Meanings::new();
    let endpoint = meanings.endpoint(2);
    assert_eq!(endpoint.identity(), "m/2");
    // The twelve costed items, the open one and its parent.
    assert_eq!(embed(&db, &endpoint, 100, minute).await.unwrap(), 14);
    let chosen = closest(super::due(&db, now, 100, Some("m/2")).await.unwrap());
    assert!(chosen.contains("Authentication 0") && chosen.contains("Authentication 1"));
    // Vectors of another model, or of another size, aren't used.
    for other in ["other/2", "m/3"] {
        assert!(
            !closest(super::due(&db, now, 100, Some(other)).await.unwrap())
                .contains("Authentication")
        );
    }

    // Embedded once; again only once its text changes.
    assert_eq!(embed(&db, &endpoint, 100, minute).await.unwrap(), 0);
    sqlx::query("update work_items set description = 'and the token' where id = $1")
        .bind(open)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(embed(&db, &endpoint, 100, minute).await.unwrap(), 1);
    assert_eq!(*meanings.calls.lock().unwrap(), 2);

    // The endpoint's vectors grow: everything is embedded again, at the size configured, and checked against it.
    meanings.size.store(3, std::sync::atomic::Ordering::Relaxed);
    assert!(
        embed(&db, &meanings.endpoint(4), 100, minute)
            .await
            .is_err()
    );
    assert_eq!(
        embed(&db, &meanings.endpoint(3), 100, minute)
            .await
            .unwrap(),
        14
    );
    let chosen = closest(super::due(&db, now, 100, Some("m/3")).await.unwrap());
    assert!(chosen.contains("Authentication 0"));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn embedding_goes_on_past_a_refused_text_within_its_rate_across_replicas(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    let refused = item(&db, graph, None, "Please refuse this", "").await;
    costed(&db, refused, 4.0).await;
    for n in 0..11 {
        let id = item(&db, graph, None, &format!("done {n}"), "").await;
        costed(&db, id, 4.0).await;
    }
    let meanings = Meanings::new();
    let endpoint = meanings.endpoint(2);
    let minute = Duration::minutes(1);
    let sent = || meanings.sent.load(std::sync::atomic::Ordering::Relaxed);
    let rows = async || -> (i64, i64) {
        sqlx::query_as(
            "select count(*) filter (where cardinality(vector) = 0), \
               count(*) filter (where cardinality(vector) = 2) from work_item_embeddings",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    // Five texts a minute, the refused call's included: it takes two, which then go on their own, and one more.
    assert_eq!(embed(&db, &endpoint, 5, minute).await.unwrap(), 3);
    assert_eq!(sent(), 5);
    // Another replica within the minute sends nothing.
    assert_eq!(embed(&db, &endpoint, 5, minute).await.unwrap(), 0);
    assert_eq!(sent(), 5);
    // Minute by minute, no more than five texts each, until all are embedded but the refused one, kept empty.
    for _ in 0..10 {
        a_minute_passes(&db).await;
        let before = sent();
        embed(&db, &endpoint, 5, minute).await.unwrap();
        assert!(sent() - before <= 5);
    }
    assert_eq!(rows().await, (1, 11));
    // It isn't sent again while it's the same text, until a day has passed, in case the refusal wasn't about it.
    let before = sent();
    embed(&db, &endpoint, 5, minute).await.unwrap();
    assert_eq!(sent(), before);
    meanings
        .refusing
        .store(false, std::sync::atomic::Ordering::Relaxed);
    sqlx::query("update work_item_embeddings set embedded_at = embedded_at - interval '2 days'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(embed(&db, &endpoint, 5, minute).await.unwrap(), 1);
    assert_eq!(rows().await, (0, 12));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn questions_are_counted_against_the_rate_as_theyre_sent(db: PgPool) {
    let graph = crate::create_graph(&db, "dev", "estimates")
        .await
        .unwrap()
        .id;
    for n in 0..12 {
        let id = item(&db, graph, None, &format!("done {n}"), "work").await;
        costed(&db, id, 4.0).await;
    }
    let now = Utc::now();
    let minute = Duration::minutes(1);
    // One replica takes three on, and sends the first.
    let slow = take(&db, 3, minute, None).await.unwrap();
    assert!(send(&db, slow[0].item, 3, minute).await.unwrap());
    // A minute on, its claims have aged out: another takes three more and sends them all.
    a_minute_passes(&db).await;
    let quick = take(&db, 3, minute, None).await.unwrap();
    assert_eq!(quick.len(), 3);
    for ask in &quick {
        assert!(send(&db, ask.item, 3, minute).await.unwrap());
    }
    // The slow one's second has no room left within that minute, and is let go to be taken on again.
    assert!(!send(&db, slow[1].item, 3, minute).await.unwrap());
    let again = super::due(&db, now + Duration::seconds(64), 100, None)
        .await
        .unwrap();
    assert!(again.iter().any(|a| a.item == slow[1].item));
    assert!(again.iter().all(|a| a.item != slow[2].item));
    // Deleting an item whose question was sent doesn't give the question back.
    sqlx::query("delete from work_items where id = $1")
        .bind(quick[0].item)
        .execute(&db)
        .await
        .unwrap();
    assert!(!send(&db, slow[2].item, 3, minute).await.unwrap());
    // One deleted since it was taken on isn't sent, and takes no room.
    a_minute_passes(&db).await;
    let later = take(&db, 3, minute, None).await.unwrap();
    sqlx::query("delete from work_items where id = $1")
        .bind(later[0].item)
        .execute(&db)
        .await
        .unwrap();
    assert!(!send(&db, later[0].item, 3, minute).await.unwrap());
    for ask in &later[1..] {
        assert!(send(&db, ask.item, 3, minute).await.unwrap());
    }
}

/// A minute passes, as far as what was taken on and sent to the model and the embeddings endpoint goes.
async fn a_minute_passes(db: &PgPool) {
    for (table, column) in [
        ("work_item_estimates", "asked_at"),
        ("work_estimate_sends", "at"),
        ("work_embedding_sends", "at"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {table} set {column} = {column} - interval '61 seconds'"
        )))
        .execute(db)
        .await
        .unwrap();
    }
}

/// What an item would be asked, as far as keeping the answer goes.
fn asking(item: Uuid) -> Ask {
    Ask {
        owner: "dev".into(),
        item,
        prompt: String::new(),
        hash: "h".into(),
        done: false,
    }
}
