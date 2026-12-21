//! What work items cost and are likely to cost (ADR 37). The runtime reads what each session linked to an item (and
//! each sub-session under one) spent from the metrics store once it has gone quiet, through the query client pacing
//! uses, and keeps it per session (`session_costs`); the costs and estimates are worked out from those rows as they're
//! read (`sloppod_work::costs`), with no query. Without a query API there are none.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SubsecRound, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::api::{ApiResult, not_found};
use crate::autopilot::pace::{self, Query};
use crate::users::User;
use crate::work::costs::{self, Estimate};
use crate::work::estimates;

/// How often sessions that went quiet are looked for.
const EVERY: Duration = Duration::from_secs(60);
/// How long a session has been quiet before what it spent is read: its agent's last exports have come in by then.
const QUIET: chrono::Duration = chrono::Duration::minutes(10);
/// The most sessions read in one pass, so a backfill doesn't come as a burst.
const AT_ONCE: i64 = 5;
/// How far behind the time a pass reads to, for exports on their way to the store to have reached it.
const LAG: chrono::Duration = chrono::Duration::minutes(1);
/// How long after the store's earliest data a session must have started to count as read whole.
const MARGIN: chrono::Duration = chrono::Duration::minutes(30);
/// How far back the store's earliest data is looked for.
const LOOKBACK: chrono::Duration = chrono::Duration::days(400);
/// How long the store's earliest data, once found, is gone by before it's looked for again (its retention moves it).
const SINCE_KEPT: chrono::Duration = chrono::Duration::hours(24);
/// How long an item's first session has been linked for its estimate then to count as the one its work started with.
const STARTED_WITHIN: chrono::Duration = chrono::Duration::hours(1);
/// How old an account's fit may be for an estimate to be shown as a share of its window.
const FIT_SHOWN: chrono::Duration = chrono::Duration::hours(24);

/// The most items the model is asked to estimate each [`EVERY`], across replicas, so the first estimates of a graph come
/// spread out.
const ASKED_AT_ONCE: usize = 3;

/// The most work items embedded each [`EVERY`].
const EMBEDDED_AT_ONCE: usize = 256;

/// How long an owner whose judgement failed is left out of the estimates.
const BACK_OFF: Duration = Duration::from_secs(15 * 60);

/// The agent whose cost counter is in dollars.
const CLAUDE_CODE: &str = "claude-code";

pub async fn run(state: AppState) {
    let Some(base) = pace::query_url(&state).map(str::to_owned) else {
        return;
    };
    let query = Query {
        http: &pace::HTTP,
        base: &base,
    };
    tokio::spawn(estimate(state.clone()));
    let mut since = Since::default();
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(e) = pass(&state.db, &query, Utc::now(), &mut since).await {
            tracing::warn!(error = ?e, "reading what sessions spent");
        }
    }
}

/// Asks the model for the estimates that are due (`sloppod_work::estimates`), up to [`ASKED_AT_ONCE`] each
/// [`EVERY`], one at a time, as judgements on the graph's owner's account. Each pass holds `estimates::pass`, so one
/// replica embeds and asks at a time and the rates hold across replicas. An owner whose judgement failed is left out
/// for [`BACK_OFF`], so an owner whose utility session can't come up doesn't hold up the others.
async fn estimate(state: AppState) {
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let window = chrono::Duration::from_std(EVERY).expect("a minute fits");
    let mut backing_off: HashMap<String, std::time::Instant> = HashMap::new();
    loop {
        every.tick().await;
        let pass = match estimates::pass(&state.db).await {
            Ok(pass) => pass,
            Err(e) => {
                tracing::warn!(error = ?e, "waiting for the cost estimates' pass");
                continue;
            }
        };
        // Embedded first, so an item's first estimate already has the anchors closest in meaning.
        let embeddings = state
            .semantic
            .as_ref()
            .map(|semantic| estimates::Embeddings {
                embedder: semantic.embedder(),
                model: semantic.model().to_owned(),
                dimensions: semantic.dimensions(),
            });
        if let Some(embeddings) = &embeddings
            && let Err(e) =
                estimates::embed(&state.db, &pass, embeddings, EMBEDDED_AT_ONCE, window).await
        {
            tracing::warn!(error = ?e, "embedding work items");
        }
        let identity = embeddings.as_ref().map(estimates::Embeddings::identity);
        for _ in 0..ASKED_AT_ONCE {
            backing_off.retain(|_, until| *until > std::time::Instant::now());
            let skip: HashSet<String> = backing_off.keys().cloned().collect();
            let ask = match estimates::take(
                &state.db,
                &pass,
                ASKED_AT_ONCE,
                window,
                identity.as_deref(),
                &skip,
            )
            .await
            {
                Ok(Some(ask)) => ask,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = ?e, "taking on an item to estimate");
                    break;
                }
            };
            tracing::info!(item = %ask.item, done = ask.done, hash = %ask.hash, "asking for an item's cost estimate");
            let reply = crate::inference::judge(
                &state,
                &ask.owner,
                "cost-estimate",
                estimates::MODEL,
                &ask.prompt,
            )
            .await;
            if reply.is_err() {
                backing_off.insert(ask.owner.clone(), std::time::Instant::now() + BACK_OFF);
            }
            let kept = match reply.as_ref().ok().and_then(estimates::answer) {
                Some(usd) => estimates::keep(&state.db, &ask, usd).await,
                None => {
                    if let Ok(reply) = &reply {
                        tracing::warn!(item = %ask.item, %reply, "a cost estimate with no figure");
                    }
                    estimates::failed(&state.db, &ask).await
                }
            };
            if let Err(e) = kept {
                tracing::warn!(error = ?e, item = %ask.item, "keeping an item's estimate");
            }
        }
    }
}

/// When the store's cost data starts, as last found, and when it was looked for.
#[derive(Debug, Default)]
pub(crate) struct Since {
    found: Option<(DateTime<Utc>, Option<DateTime<Utc>>)>,
}

impl Since {
    async fn get(
        &mut self,
        query: &Query<'_>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<DateTime<Utc>>> {
        if let Some((at, since)) = self.found
            && now < at + SINCE_KEPT
        {
            return Ok(since);
        }
        let since = earliest(query, now).await?;
        self.found = Some((now, since));
        Ok(since)
    }
}

/// When the store's earliest reading of the cost counter is: found roughly over [`LOOKBACK`], then closer around it.
async fn earliest(query: &Query<'_>, now: DateTime<Utc>) -> anyhow::Result<Option<DateTime<Utc>>> {
    let first =
        async |start: DateTime<Utc>, end: DateTime<Utc>| -> anyhow::Result<Option<DateTime<Utc>>> {
            Ok(query
                .spent(None, start, end)
                .await?
                .iter()
                .filter_map(|series| series.steps.first().map(|(at, _)| *at))
                .min_by(f64::total_cmp)
                .and_then(|at| DateTime::from_timestamp(at as i64, 0)))
        };
    let start = now - LOOKBACK;
    let Some(rough) = first(start, now).await? else {
        return Ok(None);
    };
    let step = chrono::Duration::seconds(pace::step(start, now));
    Ok(first(rough - step * 2, rough).await?.or(Some(rough)))
}

/// A session due to be read: its id, when it started, its agent, how far it was read and whether whole, how far its
/// tokens on endpoint models were read (`tokens_to`), and where reading them goes on from (`None`: its start).
type Due = (
    Uuid,
    DateTime<Utc>,
    String,
    Option<DateTime<Utc>>,
    Option<bool>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

/// How far a read from `from` goes before `end`, in whole steps: a range query evaluates every step from `from` up
/// to `end`, so what it counts stops at its last evaluation. A later pass reads on from there.
fn read_until(from: DateTime<Utc>, end: DateTime<Utc>) -> DateTime<Utc> {
    let step = pace::step(from, end);
    from + chrono::Duration::seconds((end - from).num_seconds().max(0) / step * step)
}

/// One pass: notes the estimates of items whose work has just started, reads what up to [`AT_ONCE`] quiet sessions
/// spent since it was last read, and keeps the fits that show estimates as a share of a window fresh.
///
/// What a session spent is Claude Code's cost counter, less its series on endpoint models, which it prices at Opus's
/// rates whatever the model: for those it keeps the tokens by model and type (`session_tokens`), which
/// `sloppod_work::costs` prices with what the endpoint publishes (`endpoint_prices`).
pub(crate) async fn pass(
    db: &PgPool,
    query: &Query<'_>,
    now: DateTime<Utc>,
    since: &mut Since,
) -> anyhow::Result<()> {
    costs::note_started(db, now - STARTED_WITHIN).await?;
    // A session read before its tokens were (`tokens_to` null) whose cost counter named no endpoint had none to read.
    let due: Vec<Due> = sqlx::query_as(
        "with recursive tree (id) as ( \
             select session_id from work_session_items \
             union \
             select c.id from tree t join sessions c on c.parent_id = t.id \
         ) \
         select s.id, s.created_at, s.agent, sp.read_to, sp.whole, sp.tokens_to, tk.tokens_from \
         from tree t join sessions s on s.id = t.id \
         left join session_costs sp on sp.session_id = s.id \
         cross join lateral (select coalesce(sp.tokens_to, \
           case when cardinality(sp.endpoint_locations) = 0 then sp.read_to end) as tokens_from) tk \
         where s.phase in ('parked', 'stopped') and s.active_at < $1 \
           and (sp.read_to is null or sp.read_to < s.active_at \
             or tk.tokens_from is null or tk.tokens_from < s.active_at) \
         order by s.active_at limit $2",
    )
    .bind(now - QUIET)
    .bind(AT_ONCE)
    .fetch_all(db)
    .await?;
    for (session, created_at, agent, read_to, whole, tokens_to, tokens_from) in due {
        // In whole seconds, as the query sends them, so the boundary worked out here is the one it evaluates to.
        let end = (now - LAG).trunc_subsecs(0);
        let from = read_to.unwrap_or(created_at).trunc_subsecs(0);
        let to = read_until(from, end).max(from);
        let tokens_start = tokens_from.unwrap_or(created_at).trunc_subsecs(0);
        let tokens_end = read_until(tokens_start, end).max(tokens_start);
        if to <= from && tokens_end <= tokens_start {
            continue;
        }
        let (dollars, whole, locations, tokens) = if agent != CLAUDE_CODE {
            (0.0, false, Vec::new(), HashMap::new())
        } else {
            let store = since.get(query, now).await?;
            // A read from a session's start needs its whole life in the store; a later one only that it hasn't dropped
            // what came since.
            let kept = |from: DateTime<Utc>, from_start: bool| {
                store.is_some_and(|store| {
                    from >= store
                        + if from_start {
                            MARGIN
                        } else {
                            chrono::Duration::zero()
                        }
                })
            };
            let whole = whole.unwrap_or(true)
                && kept(from, read_to.is_none())
                && kept(tokens_start, tokens_from.is_none());
            let spent = if to > from {
                query.spent(Some(session), from, end).await?
            } else {
                Vec::new()
            };
            let dollars: f64 = spent
                .iter()
                .filter(|series| series.endpoint.is_none())
                .map(|series| series.total())
                .sum();
            let mut locations: Vec<String> = spent
                .into_iter()
                .filter_map(|series| series.endpoint)
                .collect();
            locations.sort();
            locations.dedup();
            let mut tokens: HashMap<(String, String), f64> = HashMap::new();
            if tokens_end > tokens_start {
                for series in query.endpoint_tokens(session, tokens_start, end).await? {
                    *tokens
                        .entry((series.model.clone(), series.kind.clone()))
                        .or_default() += series.total();
                }
            }
            (dollars, whole, locations, tokens)
        };
        let mut tx = db.begin().await?;
        let kept = sqlx::query(
            "insert into session_costs (session_id, dollars, read_to, whole, endpoint_locations, tokens_to) \
             values ($1, $2, $3, $4, $5, $6) \
             on conflict (session_id) do update set \
               dollars = session_costs.dollars + excluded.dollars, \
               read_to = excluded.read_to, whole = excluded.whole, \
               endpoint_locations = array(select distinct l \
                 from unnest(session_costs.endpoint_locations || excluded.endpoint_locations) l order by l), \
               tokens_to = excluded.tokens_to \
             where session_costs.read_to = $7 and session_costs.tokens_to is not distinct from $8",
        )
        .bind(session)
        .bind(dollars)
        .bind(to)
        .bind(whole)
        .bind(locations)
        .bind(tokens_end)
        // Only on top of the read this one follows, so two passes reading a session at once count it once.
        .bind(read_to)
        .bind(tokens_to)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if kept {
            for ((model, kind), count) in tokens {
                sqlx::query(
                    "insert into session_tokens (session_id, model, type, tokens) values ($1, $2, $3, $4) \
                     on conflict (session_id, model, type) do update set tokens = session_tokens.tokens + excluded.tokens",
                )
                .bind(session)
                .bind(model)
                .bind(kind)
                .bind(count)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
    }
    costs::settle(db).await?;
    for account in shown_accounts(db).await? {
        if let Err(e) = pace::fitted(query, account, now).await {
            tracing::warn!(error = ?e, %account, "fitting an account's window to what its sessions spend");
        }
    }
    Ok(())
}

/// The account whose window a graph's costs are shown as a share of: the one its autopilot runs go on, or else its
/// owner's first Claude account.
const SHOWN_ACCOUNT: &str = "coalesce( \
     (select a.account from autopilot_settings a join credentials c on c.id = a.account \
      where a.graph_id = g.id and c.kind = 'claude'), \
     (select c.id from credentials c where c.owner = g.owner and c.kind = 'claude' order by c.created_at, c.id limit 1))";

/// The accounts some graph with costs is shown against.
async fn shown_accounts(db: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select distinct {SHOWN_ACCOUNT} from work_graphs g \
         where exists (select 1 from work_items i join work_session_items w on w.item_id = i.id where i.graph_id = g.id) \
           and {SHOWN_ACCOUNT} is not null"
    )))
    .fetch_all(db)
    .await
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/work/graphs/{id}/costs", get(get_costs))
}

/// A graph's costs, as `docs/api.md` ("Work", costs) has them.
#[derive(Debug, Serialize)]
struct GraphCosts {
    available: bool,
    costed: usize,
    enough: bool,
    least: usize,
    spread: Option<f64>,
    account: Option<Uuid>,
    window_per_dollar: Option<f64>,
    items: std::collections::HashMap<Uuid, ItemCost>,
}

#[derive(Debug, Serialize)]
struct ItemCost {
    actual: Option<f64>,
    estimate: Option<ItemEstimate>,
    started: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ItemEstimate {
    usd: f64,
    low: f64,
    high: f64,
    mean_usd: f64,
    ancestor: Option<Uuid>,
    neighbours: usize,
    model: bool,
    graph_usd: f64,
    model_usd: Option<f64>,
}

impl ItemEstimate {
    fn new(estimate: Estimate, spread: Option<f64>) -> Self {
        let spread = spread.unwrap_or(1.0);
        Self {
            usd: estimate.usd,
            low: estimate.usd / spread,
            high: estimate.usd * spread,
            mean_usd: estimate.mean_usd,
            ancestor: estimate.ancestor,
            neighbours: estimate.neighbours,
            model: estimate.model_usd.is_some(),
            graph_usd: estimate.graph_usd,
            model_usd: estimate.model_usd,
        }
    }
}

async fn get_costs(
    State(state): State<AppState>,
    User(user): User,
    Path(graph): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let items = crate::work::graph_items(&state.db, &user, graph)
        .await?
        .ok_or_else(not_found)?;
    let available = pace::query_url(&state).is_some();
    Ok(Json(
        graph_costs(&state.db, graph, &items, available, Utc::now()).await?,
    ))
}

async fn graph_costs(
    db: &PgPool,
    graph: Uuid,
    items: &[crate::work::Item],
    available: bool,
    now: DateTime<Utc>,
) -> sqlx::Result<GraphCosts> {
    let mut found = GraphCosts {
        available,
        costed: 0,
        enough: false,
        least: costs::ENOUGH,
        spread: None,
        account: None,
        window_per_dollar: None,
        items: Default::default(),
    };
    if !available {
        return Ok(found);
    }
    let costs = costs::load(db, graph).await?;
    let started = costs::started(db, graph).await?;
    found.costed = costs.costed();
    found.enough = costs.enough();
    found.spread = costs.spread();
    found.account = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select {SHOWN_ACCOUNT} from work_graphs g where g.id = $1"
    )))
    .bind(graph)
    .fetch_one(db)
    .await?;
    found.window_per_dollar = found
        .account
        .and_then(|account| pace::fit_read_since(account, now - FIT_SHOWN))
        .map(|fit| fit.per_dollar);
    for item in items {
        let estimate = match item.state.as_str() {
            "open" | "active" => costs.estimate(item.id),
            _ => None,
        };
        let cost = ItemCost {
            actual: costs.actual(item.id),
            estimate: estimate.map(|e| ItemEstimate::new(e, found.spread)),
            started: started.get(&item.id).copied(),
        };
        if cost.actual.is_some() || cost.estimate.is_some() || cost.started.is_some() {
            found.items.insert(item.id, cost);
        }
    }
    Ok(found)
}

#[cfg(test)]
#[path = "costs_tests.rs"]
mod tests;
