use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::autopilot::pace::test_util::{at, query_api, recording_query_api, selects, series};
use crate::work::rules::{LinkKind, Role};
use crate::work::{Actor, NewItem, NewLink};

const DEV: Actor = Actor {
    user: "dev",
    session: None,
};

async fn item(db: &PgPool, graph: Uuid, title: &str) -> Uuid {
    let new = NewItem {
        title: title.into(),
        description: String::new(),
        parent_id: None,
        after: None,
    };
    crate::work::create_item(db, DEV, graph, &new)
        .await
        .unwrap()
        .id
}

/// A session linked to `item` that started at `started` and went quiet at `quiet` (minutes, as [`at`] has them).
async fn linked_session(db: &PgPool, item: Uuid, started: i64, quiet: i64) -> Uuid {
    let session = sloppod_db::test_util::session(db, "dev").await;
    let new = NewLink {
        kind: LinkKind::Session,
        target: session.to_string(),
        role: Role::Related,
    };
    crate::work::add_link(db, DEV, item, &new).await.unwrap();
    sqlx::query(
        "update sessions set phase = 'parked', created_at = $2, active_at = $3 where id = $1",
    )
    .bind(session)
    .bind(at(started))
    .bind(at(quiet))
    .execute(db)
    .await
    .unwrap();
    session
}

async fn done(db: &PgPool, items: &[Uuid]) {
    sqlx::query("update work_items set state = 'done' where id = any($1)")
        .bind(items)
        .execute(db)
        .await
        .unwrap();
}

/// What a session spent, as Claude Code exports it: a delta series of its cost counter.
fn cost(session: Uuid, readings: &[(i64, f64)]) -> serde_json::Value {
    series(
        json!({"__name__": "claude_code.cost.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string()}),
        readings,
    )
}

async fn spend(db: &PgPool, session: Uuid) -> Option<(f64, bool)> {
    sqlx::query_as("select dollars, whole from session_costs where session_id = $1")
        .bind(session)
        .fetch_optional(db)
        .await
        .unwrap()
}

/// Passes until every quiet session is read, at `now`.
async fn read_all(db: &PgPool, base: &str, now: i64) {
    let http = reqwest::Client::new();
    let query = Query { http: &http, base };
    let mut since = Since::default();
    for _ in 0..5 {
        pass(db, &query, at(now), &mut since).await.unwrap();
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_quiet_sessions_spend_is_read_and_read_again_once_it_has_been_woken(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let first = item(&db, graph, "first").await;
    let session = linked_session(&db, first, 60, 120).await;
    // One that started before the store's data did.
    let older = linked_session(&db, item(&db, graph, "older").await, -10, 30).await;
    let other = Uuid::now_v7();
    let base = query_api(vec![
        cost(older, &[(0, 1.0), (30, 1.0)]),
        cost(session, &[(70, 2.0), (110, 1.5), (300, 4.0)]),
        cost(other, &[(80, 9.0)]),
    ])
    .await;
    let http = reqwest::Client::new();
    let query = Query {
        http: &http,
        base: &base,
    };
    let mut since = Since::default();

    // Not quiet for long enough yet.
    pass(&db, &query, at(125), &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, None);
    pass(&db, &query, at(200), &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, Some((3.5, true)));
    assert_eq!(spend(&db, older).await, Some((2.0, false)));

    // Read again only once it has been woken and gone quiet again, from where the last read stopped.
    pass(&db, &query, at(250), &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, Some((3.5, true)));
    sqlx::query("update sessions set active_at = $2 where id = $1")
        .bind(session)
        .bind(at(310))
        .execute(&db)
        .await
        .unwrap();
    pass(&db, &query, at(330), &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, Some((7.5, true)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn items_are_estimated_from_the_costs_of_finished_ones_once_there_are_enough(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let mut finished = Vec::new();
    // The store's data starts well before the sessions.
    let mut series = vec![cost(Uuid::now_v7(), &[(0, 0.5)])];
    for (i, dollars) in [1.0, 2.0, 2.0, 4.0, 4.0, 4.0, 4.0, 4.0, 8.0, 8.0, 16.0]
        .into_iter()
        .enumerate()
    {
        let id = item(&db, graph, &format!("finished {i}")).await;
        let start = 60 + 10 * i as i64;
        let session = linked_session(&db, id, start, start + 5).await;
        series.push(cost(session, &[(start + 1, dollars)]));
        finished.push(id);
    }
    // The first two held back: with nine costed items the graph has too few to estimate anything.
    let base = query_api(series).await;
    let next = item(&db, graph, "next").await;
    done(&db, &finished[2..]).await;
    read_all(&db, &base, 400).await;
    let items = crate::work::graph_items(&db, "dev", graph)
        .await
        .unwrap()
        .unwrap();
    let costs = graph_costs(&db, graph, &items, true, at(400))
        .await
        .unwrap();
    assert_eq!((costs.costed, costs.enough, costs.least), (9, false, 10));
    assert!(!costs.items.contains_key(&next));
    assert_eq!(costs.items[&finished[10]].actual, Some(16.0));

    // With eleven, the next item is estimated at their median, within the factor that held half of them.
    done(&db, &finished[..2]).await;
    let items = crate::work::graph_items(&db, "dev", graph)
        .await
        .unwrap()
        .unwrap();
    let costs = graph_costs(&db, graph, &items, true, at(400))
        .await
        .unwrap();
    assert!(costs.enough);
    assert_eq!(costs.spread, Some(2.0));
    let estimate = costs.items[&next].estimate.as_ref().unwrap();
    assert_eq!((estimate.usd, estimate.low, estimate.high), (4.0, 2.0, 8.0));
    assert_eq!((estimate.ancestor, estimate.neighbours), (None, 11));
    assert_eq!(costs.items[&finished[0]].actual, Some(1.0));
    // Done items show their cost, not an estimate.
    assert!(costs.items[&finished[0]].estimate.is_none());
    assert!(!estimate.model && estimate.model_usd.is_none());

    // A model's estimates: of each done item, at twice what it cost, and of the next at $32. Corrected by a half to
    // $16, it's averaged with the graph's $4; each done item is estimated as it would be from the others the same way.
    for (id, dollars) in finished
        .iter()
        .zip([1.0, 2.0, 2.0, 4.0, 4.0, 4.0, 4.0, 4.0, 8.0, 8.0, 16.0])
        .chain([(&next, 16.0)])
    {
        sqlx::query(
            "insert into work_item_estimates (item_id, usd, hash, done, asked_at) values ($1, $2, 'h', $3, now())",
        )
        .bind(id)
        .bind(2.0 * dollars)
        .bind(*id != next)
        .execute(&db)
        .await
        .unwrap();
    }
    let costs = graph_costs(&db, graph, &items, true, at(400))
        .await
        .unwrap();
    let estimate = costs.items[&next].estimate.as_ref().unwrap();
    assert!(estimate.model);
    assert_eq!((estimate.graph_usd, estimate.model_usd), (4.0, Some(16.0)));
    assert_eq!(estimate.usd, 8.0);
    let spread = costs.spread.unwrap();
    assert!(spread < 2.0, "{spread}");
    assert_eq!(estimate.high, 8.0 * spread);

    // Without a query API, there are none.
    let costs = graph_costs(&db, graph, &items, false, at(400))
        .await
        .unwrap();
    assert!(!costs.available && costs.items.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_items_estimate_is_kept_when_its_work_starts(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    // The store's data starts well before the sessions.
    let mut series = vec![cost(Uuid::now_v7(), &[(0, 0.5)])];
    let mut finished = Vec::new();
    for i in 0..10 {
        let id = item(&db, graph, &format!("finished {i}")).await;
        let session = linked_session(&db, id, 60, 70).await;
        series.push(cost(session, &[(61, 3.0)]));
        finished.push(id);
    }
    done(&db, &finished).await;
    let base = query_api(series).await;
    read_all(&db, &base, 400).await;
    // Its work starts now: the estimate it had is kept, and stays once it's done.
    let next = item(&db, graph, "next").await;
    let working = sloppod_db::test_util::session(&db, "dev").await;
    let link = NewLink {
        kind: LinkKind::Session,
        target: working.to_string(),
        role: Role::Related,
    };
    crate::work::add_link(&db, DEV, next, &link).await.unwrap();
    crate::work::costs::note_started(&db, Utc::now() - STARTED_WITHIN)
        .await
        .unwrap();
    let items = crate::work::graph_items(&db, "dev", graph)
        .await
        .unwrap()
        .unwrap();
    let costs = graph_costs(&db, graph, &items, true, Utc::now())
        .await
        .unwrap();
    assert_eq!(costs.items[&next].started, Some(3.0));
}

/// A query API that answers as a store does: each delta series' `sum_over_time(…[step])` evaluated every step from
/// `start` through `end`, over its raw exports (when, in seconds, and dollars).
async fn evaluating_api(exports: Vec<(Uuid, Vec<(i64, f64)>)>) -> String {
    use axum::extract::Query as Params;
    use std::collections::HashMap;
    let app = axum::Router::new().route(
        "/api/v1/query_range",
        axum::routing::get(move |Params(params): Params<HashMap<String, String>>| {
            let exports = exports.clone();
            async move {
                let number = |name: &str| params[name].parse::<i64>().unwrap();
                let (start, end, step) = (number("start"), number("end"), number("step"));
                let result: Vec<serde_json::Value> = if params["query"].starts_with("sum_over_time(") {
                    exports
                        .iter()
                        .filter(|(session, _)| selects(&params["query"], &json!({"sloppod.session.id": session.to_string()})))
                        .map(|(session, points)| {
                            let values: Vec<serde_json::Value> = (0..)
                                .map(|i| start + i * step)
                                .take_while(|at| *at <= end)
                                // A step with no exports in it has no reading, as in a store.
                                .filter_map(|at| {
                                    let within: Vec<f64> = points
                                        .iter()
                                        .filter(|(when, _)| *when > at - step && *when <= at)
                                        .map(|(_, dollars)| *dollars)
                                        .collect();
                                    (!within.is_empty())
                                        .then(|| json!([at, within.iter().sum::<f64>().to_string()]))
                                })
                                .collect();
                            json!({
                                "metric": {"__name__": "claude_code.cost.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string()},
                                "values": values,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                axum::Json(json!({"status": "success", "data": {"resultType": "matrix", "result": result}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    base
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_long_sessions_last_exports_are_read_though_its_span_is_no_whole_number_of_steps(
    db: PgPool,
) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let item = item(&db, graph, "long").await;
    // Two weeks or so: readings come 1201 seconds apart, and the last one falls short of `now`. The times aren't whole
    // seconds, as the database's and the clock's aren't.
    let started = at(0) + chrono::Duration::milliseconds(900);
    let now = started
        + chrono::Duration::seconds(1201 * 1000 + 999)
        + chrono::Duration::milliseconds(200);
    let quiet = now - chrono::Duration::minutes(11);
    let session = linked_session(&db, item, 0, 0).await;
    sqlx::query("update sessions set created_at = $2, active_at = $3 where id = $1")
        .bind(session)
        .bind(started)
        .bind(quiet)
        .execute(&db)
        .await
        .unwrap();
    let base = evaluating_api(vec![
        // The store's data starts well before it.
        (
            Uuid::now_v7(),
            vec![((started - chrono::Duration::hours(2)).timestamp(), 0.5)],
        ),
        (
            session,
            vec![
                (started.timestamp() + 600, 1.0),
                // Its last export, after the last reading a query to `now` gets.
                ((quiet - chrono::Duration::minutes(1)).timestamp(), 2.0),
            ],
        ),
    ])
    .await;
    let http = reqwest::Client::new();
    let query = Query {
        http: &http,
        base: &base,
    };
    let mut since = Since::default();
    // The first read stops at its last reading, before the last export; the next pass reads on from there.
    pass(&db, &query, now, &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, Some((1.0, true)));
    pass(&db, &query, now + chrono::Duration::minutes(1), &mut since)
        .await
        .unwrap();
    assert_eq!(spend(&db, session).await, Some((3.0, true)));
    // Read to past its last activity, it isn't read again, and nothing is counted twice.
    pass(&db, &query, now + chrono::Duration::minutes(20), &mut since)
        .await
        .unwrap();
    assert_eq!(spend(&db, session).await, Some((3.0, true)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn what_a_session_exports_while_a_pass_reads_it_is_counted_once(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let item = item(&db, graph, "woken").await;
    let session = linked_session(&db, item, 60, 100).await;
    let now = at(200);
    let base = evaluating_api(vec![
        (Uuid::now_v7(), vec![(at(0).timestamp(), 0.5)]),
        (
            session,
            vec![
                (at(70).timestamp(), 1.0),
                // Woken as the pass reads it, it exports just after the pass's time.
                ((now + chrono::Duration::seconds(10)).timestamp(), 2.0),
            ],
        ),
    ])
    .await;
    let http = reqwest::Client::new();
    let query = Query {
        http: &http,
        base: &base,
    };
    let mut since = Since::default();
    pass(&db, &query, now, &mut since).await.unwrap();
    assert_eq!(spend(&db, session).await, Some((1.0, true)));
    sqlx::query("update sessions set active_at = $2 where id = $1")
        .bind(session)
        .bind(now + chrono::Duration::seconds(10))
        .execute(&db)
        .await
        .unwrap();
    for minutes in [20, 21, 40] {
        pass(
            &db,
            &query,
            now + chrono::Duration::minutes(minutes),
            &mut since,
        )
        .await
        .unwrap();
    }
    assert_eq!(spend(&db, session).await, Some((3.0, true)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_exported_cumulatively_is_read_from_nothing(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let cumulative = |session: Uuid, readings: &[(i64, f64)]| {
        series(
            json!({"__name__": "claude_code.cost.usage", "sloppod.session.id": session.to_string()}),
            readings,
        )
    };
    let twice = linked_session(&db, item(&db, graph, "twice").await, 60, 100).await;
    let once = linked_session(&db, item(&db, graph, "once").await, 60, 100).await;
    let base = query_api(vec![
        cost(Uuid::now_v7(), &[(0, 0.5)]),
        // Its counter's first reading is all it had spent by then.
        cumulative(twice, &[(70, 2.0), (80, 5.0)]),
        cumulative(once, &[(70, 4.0)]),
    ])
    .await;
    read_all(&db, &base, 200).await;
    assert_eq!(spend(&db, twice).await, Some((5.0, true)));
    assert_eq!(spend(&db, once).await, Some((4.0, true)));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_is_read_from_its_own_series_alone(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    // Under the label as the runtime exports it, or as a store that converts names has it.
    let converted = |session: Uuid, readings: &[(i64, f64)]| {
        series(
            json!({"__name__": "claude_code_cost_usage_USD_total", "sloppod.temporality": "delta", "sloppod_session_id": session.to_string()}),
            readings,
        )
    };
    let exported = linked_session(&db, item(&db, graph, "exported").await, 60, 100).await;
    let renamed = linked_session(&db, item(&db, graph, "converted").await, 60, 100).await;
    let (base, asked) = recording_query_api(vec![
        cost(Uuid::now_v7(), &[(0, 0.5)]),
        cost(exported, &[(70, 1.0), (80, 2.0)]),
        converted(renamed, &[(70, 4.0)]),
        // Another session's, in its span and under either spelling: the store isn't asked for them.
        cost(Uuid::now_v7(), &[(75, 8.0)]),
        converted(Uuid::now_v7(), &[(75, 16.0)]),
    ])
    .await;
    read_all(&db, &base, 200).await;
    assert_eq!(spend(&db, exported).await, Some((3.0, true)));
    assert_eq!(spend(&db, renamed).await, Some((4.0, true)));
    // The store is asked for each session's series under either spelling, not for every session's.
    let asked = asked.lock().unwrap();
    for session in [exported, renamed] {
        assert!(asked.iter().any(|query| {
            query.contains(&format!("\"sloppod.session.id\"=\"{session}\""))
                && query.contains(&format!("\"sloppod_session_id\"=\"{session}\""))
        }));
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn what_claude_code_counted_on_an_endpoint_model_is_left_out(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let session = linked_session(&db, item(&db, graph, "moved").await, 60, 100).await;
    // One the release before read, at Anthropic's rates, into the table it keeps: read here from the start.
    let before = linked_session(&db, item(&db, graph, "before").await, 60, 100).await;
    sqlx::query("insert into session_spend (session_id, dollars, read_to, whole) values ($1, 165.0, $2, true)")
        .bind(before)
        .bind(at(150))
        .execute(&db)
        .await
        .unwrap();
    // Exports at Anthropic's rates while on endpoints' models, under either spelling of the label.
    let on_endpoint = |session: Uuid, label: &str, model: &str, readings: &[(i64, f64)]| {
        series(
            json!({"__name__": "claude_code.cost.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string(), label: model}),
            readings,
        )
    };
    let base = query_api(vec![
        // Another session's, from when the store's data starts.
        cost(Uuid::now_v7(), &[(0, 0.5)]),
        cost(session, &[(70, 1.0)]),
        on_endpoint(
            session,
            "sloppod.model",
            "endpoint:litellm/ns/p:deepseek:flash",
            &[(80, 164.0)],
        ),
        on_endpoint(
            session,
            "sloppod_model",
            "endpoint:team:deepseek",
            &[(90, 50.0)],
        ),
        cost(before, &[(70, 1.0)]),
        on_endpoint(
            before,
            "sloppod.model",
            "endpoint:litellm/ns/p:deepseek",
            &[(80, 164.0)],
        ),
    ])
    .await;
    read_all(&db, &base, 200).await;
    let locations = async |session: Uuid| -> Option<Vec<String>> {
        sqlx::query_scalar("select endpoint_locations from session_costs where session_id = $1")
            .bind(session)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(spend(&db, session).await, Some((1.0, true)));
    assert_eq!(
        locations(session).await,
        Some(vec!["litellm/ns/p".to_owned(), "team".to_owned()])
    );
    assert_eq!(spend(&db, before).await, Some((1.0, true)));
    assert_eq!(
        locations(before).await,
        Some(vec!["litellm/ns/p".to_owned()])
    );
}

/// What a session used on an endpoint model, as Claude Code exports it: a delta series of its token counter of a type.
fn endpoint_tokens(
    session: Uuid,
    model: &str,
    kind: &str,
    readings: &[(i64, f64)],
) -> serde_json::Value {
    series(
        json!({"__name__": "claude_code.token.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string(), "sloppod.model": model, "type": kind}),
        readings,
    )
}

async fn tokens(db: &PgPool, session: Uuid) -> Vec<(String, String, f64)> {
    sqlx::query_as(
        "select model, type, tokens from session_tokens where session_id = $1 order by model, type",
    )
    .bind(session)
    .fetch_all(db)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_sessions_tokens_on_endpoint_models_are_kept_by_model_and_type(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let flash = "endpoint:litellm/ai/main:deepseek-v4.1-flash";
    let flash_item = item(&db, graph, "flash").await;
    let session = linked_session(&db, flash_item, 60, 100).await;
    // One read by the release before tokens were, from the start: its tokens are read from its start, its cost isn't
    // read again.
    let earlier = linked_session(&db, item(&db, graph, "earlier").await, 60, 100).await;
    sqlx::query(
        "insert into session_costs (session_id, dollars, read_to, whole, endpoint_locations) \
         values ($1, 1.0, $2, true, '{litellm/ai/main}')",
    )
    .bind(earlier)
    .bind(at(150))
    .execute(&db)
    .await
    .unwrap();
    let on_endpoint = |session: Uuid, readings: &[(i64, f64)]| {
        series(
            json!({"__name__": "claude_code.cost.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string(), "sloppod.model": flash}),
            readings,
        )
    };
    let base = query_api(vec![
        // Another session's, from when the store's data starts.
        cost(Uuid::now_v7(), &[(0, 0.5)]),
        cost(session, &[(70, 1.0)]),
        on_endpoint(session, &[(80, 164.0)]),
        endpoint_tokens(session, flash, "input", &[(80, 1000.0), (90, 500.0)]),
        endpoint_tokens(session, flash, "output", &[(80, 200.0)]),
        endpoint_tokens(session, flash, "cacheRead", &[(90, 30000.0)]),
        // Not on an endpoint model: its cost counter has it.
        series(
            json!({"__name__": "claude_code.token.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string(), "type": "input"}),
            &[(70, 99.0)],
        ),
        cost(earlier, &[(70, 1.0)]),
        on_endpoint(earlier, &[(80, 164.0)]),
        endpoint_tokens(earlier, flash, "output", &[(80, 70.0)]),
    ])
    .await;
    read_all(&db, &base, 200).await;
    assert_eq!(spend(&db, session).await, Some((1.0, true)));
    assert_eq!(
        tokens(&db, session).await,
        vec![
            (flash.to_owned(), "cacheRead".to_owned(), 30000.0),
            (flash.to_owned(), "input".to_owned(), 1500.0),
            (flash.to_owned(), "output".to_owned(), 200.0),
        ]
    );
    assert_eq!(spend(&db, earlier).await, Some((1.0, true)));
    assert_eq!(
        tokens(&db, earlier).await,
        vec![(flash.to_owned(), "output".to_owned(), 70.0)]
    );
    let tokens_to: Option<DateTime<Utc>> =
        sqlx::query_scalar("select tokens_to from session_costs where session_id = $1")
            .bind(earlier)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(tokens_to.is_some_and(|to| to >= at(100)));

    // Priced at what the endpoint publishes, the item costs its counter's dollars off endpoints and its tokens.
    sqlx::query(
        "insert into endpoint_prices (model, input, output, cache_read, fetched_at) values ($1, 1e-6, 2e-6, 1e-7, now())",
    )
    .bind(flash)
    .execute(&db)
    .await
    .unwrap();
    done(&db, &[flash_item]).await;
    let actual = crate::work::costs::load(&db, graph)
        .await
        .unwrap()
        .actual(flash_item);
    // $1 off endpoints, 1,500 input tokens, 200 output and 30,000 cache reads.
    let expected = 1.0 + 1500.0 * 1e-6 + 200.0 * 2e-6 + 30000.0 * 1e-7;
    assert!(
        actual.is_some_and(|a| (a - expected).abs() < 1e-9),
        "{actual:?}"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_with_endpoint_cost_and_no_tokens_there_leaves_its_item_uncosted(db: PgPool) {
    let graph = crate::work::create_graph(&db, "dev", "costs")
        .await
        .unwrap()
        .id;
    let flash = "endpoint:litellm/ai/main:deepseek-v4.1-flash";
    let glm = "endpoint:team:glm-5.2";
    let on_endpoint = |session: Uuid, model: &str, readings: &[(i64, f64)]| {
        series(
            json!({"__name__": "claude_code.cost.usage", "sloppod.temporality": "delta", "sloppod.session.id": session.to_string(), "sloppod.model": model}),
            readings,
        )
    };
    // Its cost counter says it used an endpoint model, but none of its tokens reached the store.
    let lost_item = item(&db, graph, "lost").await;
    let lost = linked_session(&db, lost_item, 60, 100).await;
    // On two endpoints, with tokens of only one.
    let half_item = item(&db, graph, "half").await;
    let half = linked_session(&db, half_item, 60, 100).await;
    // Tokens on every endpoint its counter names: the control.
    let whole_item = item(&db, graph, "whole").await;
    let whole = linked_session(&db, whole_item, 60, 100).await;
    let base = query_api(vec![
        // Another session's, from when the store's data starts.
        cost(Uuid::now_v7(), &[(0, 0.5)]),
        cost(lost, &[(70, 1.0)]),
        on_endpoint(lost, flash, &[(80, 164.0)]),
        cost(half, &[(70, 1.0)]),
        on_endpoint(half, flash, &[(80, 164.0)]),
        on_endpoint(half, glm, &[(85, 20.0)]),
        endpoint_tokens(half, flash, "input", &[(80, 1000.0)]),
        cost(whole, &[(70, 1.0)]),
        on_endpoint(whole, flash, &[(80, 164.0)]),
        on_endpoint(whole, glm, &[(85, 20.0)]),
        endpoint_tokens(whole, flash, "input", &[(80, 1000.0)]),
        endpoint_tokens(whole, glm, "output", &[(85, 100.0)]),
    ])
    .await;
    read_all(&db, &base, 200).await;
    for model in [flash, glm] {
        sqlx::query(
            "insert into endpoint_prices (model, input, output, fetched_at) values ($1, 1e-6, 2e-6, now())",
        )
        .bind(model)
        .execute(&db)
        .await
        .unwrap();
    }
    done(&db, &[lost_item, half_item, whole_item]).await;
    crate::work::costs::settle(&db).await.unwrap();
    let costs = crate::work::costs::load(&db, graph).await.unwrap();
    assert_eq!(costs.actual(lost_item), None);
    assert_eq!(costs.actual(half_item), None);
    let expected = 1.0 + 1000.0 * 1e-6 + 100.0 * 2e-6;
    let actual = costs.actual(whole_item);
    assert!(
        actual.is_some_and(|a| (a - expected).abs() < 1e-9),
        "{actual:?}"
    );

    // Woken since: it keeps the cost settled from its tokens, kept apart from what the release before settles.
    sqlx::query("update work_item_costs set settled_usd = 99.0 where item_id = $1")
        .bind(whole_item)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("update sessions set active_at = $2 where id = $1")
        .bind(whole)
        .bind(at(300))
        .execute(&db)
        .await
        .unwrap();
    let costs = crate::work::costs::load(&db, graph).await.unwrap();
    let actual = costs.actual(whole_item);
    assert!(
        actual.is_some_and(|a| (a - expected).abs() < 1e-9),
        "{actual:?}"
    );
}
