//! Graph autopilot (ADR 32, #543): while the owner is away, a run hands one of their accounts over until a time they
//! pick, and the runtime starts sessions for the graph's ready unattended items, as many at once as its slots allow.
//! Each starts as clicking a ready item would, with review required, a model grant naming only the run's account, and
//! a standing approval of its pull requests and stacks with auto-merge. An idle session is parked, giving up its slot
//! but keeping its item; at the run's end its sessions are parked and held, woken only by the owner or the next run.
//!
//! Twenty minutes before the end a run drains: it starts nothing more, and its sessions are told to wrap up, handing
//! their items back with a note and their branch for the next run to carry on from.
//!
//! On an account with usage limits, a run starts sessions only as fast as its five-hour windows have room for, measured
//! from the quota gauges ([`pace`]); on an endpoint it fills its slots. A run can end with a session that writes its
//! digest ([`digest`]).

pub mod api;
pub mod digest;
#[cfg(test)]
mod digest_tests;
pub mod pace;
pub mod suggest;
#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use opentelemetry::KeyValue;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sloppod_contracts::forge::is_hosted;
use sloppod_contracts::{Grant, capability, find_repo};
use sloppod_protocol::api::{ReviewPolicy, StartingGrant};
use sqlx::PgPool;
use uuid::Uuid;

use crate::credentials::{CredentialRow, ENDPOINT};
use crate::{AppState, db, lifecycle, limits};
use sloppod_base::locks::{Held, LOCKS, Locks};
pub use sloppod_db::autopilot::RunStart;
#[cfg(test)]
use sloppod_db::autopilot::{adopt, held, release_held};
use sloppod_db::autopilot::{approve_woken, hold};

/// The agent autopilot's sessions run.
const AGENT: &str = "claude-code";

/// How often the controller looks at the runs going.
pub const EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// How long one of a run's sessions has to have been quiet before it's parked, giving up its slot.
const IDLE_AFTER: chrono::Duration = chrono::Duration::minutes(5);

/// How long before its end a run starts nothing more and tells its sessions to wrap up.
pub const DRAIN: chrono::Duration = chrono::Duration::minutes(20);

/// How soon a run's end can be at the earliest: past [`DRAIN`], with a minute to spare.
pub const SOONEST: chrono::Duration = DRAIN.checked_add(&chrono::Duration::minutes(1)).unwrap();

/// The longest a run can be set to go for.
const LONGEST: chrono::Duration = chrono::Duration::days(7);

/// How long an aimed run can be stuck, with nothing it may start and nothing of its own to move it, before it ends.
pub const STUCK_FOR: chrono::Duration = chrono::Duration::hours(12);

/// What a standing approval leaves out unless the owner says otherwise: designs are agreed before they're built.
pub fn default_excluded_paths() -> Vec<String> {
    vec!["docs/adr/".to_owned()]
}

/// A graph's autopilot settings.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Settings {
    pub graph_id: Uuid,
    /// The account a run hands over: a Claude account, or one of the owner's endpoints.
    pub account: Option<Uuid>,
    /// How many sessions a run has going at once.
    pub slots: i32,
    /// The model its sessions run on; the agent's default when none.
    pub model: Option<String>,
    /// What each session starts with beyond what its item gives it, as a starting set.
    pub grants: Value,
    /// Paths a pull request may not touch and still be approved without the owner.
    pub excluded_paths: Vec<String>,
    /// Whether a run's sessions get a standing approval of their pull requests and stacks; off, they wait for the owner.
    pub auto_approve: bool,
    /// Whether a run ends with a session that writes its digest ([`digest`]).
    pub digest: bool,
}

impl Settings {
    fn default_for(graph: Uuid) -> Self {
        Self {
            graph_id: graph,
            account: None,
            slots: 2,
            model: None,
            grants: json!([]),
            excluded_paths: default_excluded_paths(),
            auto_approve: true,
            digest: true,
        }
    }

    pub fn starting_grants(&self) -> Vec<StartingGrant> {
        serde_json::from_value(self.grants.clone()).unwrap_or_default()
    }
}

/// The settings as the owner sends them: every field, replacing what was there.
#[derive(Debug, Deserialize)]
pub struct SettingsChange {
    pub account: Option<Uuid>,
    pub slots: i32,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub grants: Vec<StartingGrant>,
    #[serde(default = "default_excluded_paths")]
    pub excluded_paths: Vec<String>,
    #[serde(default = "approve_by_default")]
    pub auto_approve: bool,
    #[serde(default = "digest_by_default")]
    pub digest: bool,
}

fn digest_by_default() -> bool {
    true
}

fn approve_by_default() -> bool {
    true
}

/// A run: the owner's start, until the time they want the account back, or until the item it's aimed at is done.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Run {
    pub id: Uuid,
    pub graph_id: Uuid,
    pub owner: String,
    pub account: Uuid,
    pub started_at: DateTime<Utc>,
    /// The time picked; for a run aimed at an item, [`LONGEST`] from its start.
    pub ends_at: DateTime<Utc>,
    pub stopped_at: Option<DateTime<Utc>>,
    /// `ended` at its time, `spent` once its last window has nothing to start, `stopped` by the owner, or for an aimed
    /// run, `done` once its target is done, `dropped` once it's dropped or gone, and `stuck` once it has been stuck for
    /// [`STUCK_FOR`].
    pub stop_reason: Option<String>,
    /// Whether its sessions were let go to finish when it stopped, rather than held.
    pub released: bool,
    /// When the owner stopped it to wrap its sessions up: it starts nothing more, and ends [`DRAIN`] after it.
    pub stop_requested_at: Option<DateTime<Utc>>,
    /// The item it's aimed at: it starts only what that needs, and ends once it's done.
    pub target: Option<Uuid>,
    /// The session started alongside an aimed run to groom what its target needs that isn't marked unattended.
    pub groomer: Option<Uuid>,
    /// What it waited on when its last pass with a free slot found nothing it may start (empty for a run until a
    /// time); `None` once it starts or wakes something, or its slots are full.
    pub waiting_on: Option<sqlx::types::Json<Vec<Waiting>>>,
    /// Since when an aimed run has been stuck: nothing it may start, and nothing of its own to move it ([`moving`]).
    pub stuck_since: Option<DateTime<Utc>>,
    /// The account's windows as it started and as it stopped ([`quota_snapshot`]), for the dashboard's view of it.
    pub quota_at_start: Option<Value>,
    pub quota_at_stop: Option<Value>,
    /// The session that writes its digest, what it wrote and when, or why it couldn't start ([`digest`]).
    pub digest_session: Option<Uuid>,
    pub digest: Option<String>,
    pub digest_at: Option<DateTime<Utc>>,
    pub digest_error: Option<String>,
    /// Whether its sessions' pull requests and stacks are approved once their review passes: the settings' value when
    /// it started.
    pub auto_approve: bool,
}

impl Run {
    /// When it starts nothing more and tells its sessions to wrap up.
    pub fn drains_at(&self) -> DateTime<Utc> {
        self.ends_at - DRAIN
    }
}

/// An account's five-hour and weekly windows at `now`, as a run keeps them at its start and stop: `{five_hour,
/// seven_day}`, each `{utilization, resets_at}`. `None` without a quota report, as for an endpoint.
pub async fn quota_snapshot(
    db: &PgPool,
    account: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Value>> {
    let Some(quota) = crate::quota::for_credential(db, account, now).await? else {
        return Ok(None);
    };
    let mut snapshot = serde_json::Map::new();
    for name in ["five_hour", "seven_day"] {
        if let Some(window) = quota.windows.iter().find(|w| w.window == name) {
            snapshot.insert(
                name.into(),
                json!({"utilization": window.utilization, "resets_at": window.resets_at}),
            );
        }
    }
    Ok((!snapshot.is_empty()).then_some(Value::Object(snapshot)))
}

const RUN_COLUMNS: &str = "id, graph_id, owner, account, started_at, ends_at, stopped_at, stop_reason, released, \
                           stop_requested_at, target, groomer, waiting_on, stuck_since, quota_at_start, quota_at_stop, \
                           digest_session, digest, digest_at, digest_error, auto_approve";

/// A session a run started or woke.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RunSession {
    pub session_id: Uuid,
    pub title: String,
    pub phase: String,
    pub deleted: bool,
    pub item_id: Option<Uuid>,
    pub item_title: Option<String>,
    /// Whether the run woke it, held from an earlier one, rather than starting it.
    pub woken: bool,
    pub added_at: DateTime<Utc>,
    /// Whether it's still the run's: not let go, settled, woken by the owner or taken over by a later run.
    pub current: bool,
    /// When the run told it to wrap up, and when it did.
    pub told_to_wrap_up_at: Option<DateTime<Utc>>,
    pub wrapped_up_at: Option<DateTime<Utc>>,
    /// How long it has held one of the run's slots, counted a minute at a time ([`pace::count_slots`]).
    pub slot_seconds: i32,
}

/// One of the owner's graphs' settings: the defaults until they're set. `None` when the graph isn't theirs.
pub async fn settings(db: &PgPool, owner: &str, graph: Uuid) -> sqlx::Result<Option<Settings>> {
    if crate::work::graph(db, owner, graph).await?.is_none() {
        return Ok(None);
    }
    let saved: Option<Settings> = sqlx::query_as(
        "select graph_id, account, slots, model, grants, excluded_paths, digest, auto_approve from autopilot_settings \
         where graph_id = $1",
    )
    .bind(graph)
    .fetch_optional(db)
    .await?;
    Ok(Some(saved.unwrap_or_else(|| Settings::default_for(graph))))
}

/// Checks the owner's settings for a graph and saves them; `Err` says what's wrong with them.
pub async fn save_settings(
    state: &AppState,
    owner: &str,
    graph: Uuid,
    change: SettingsChange,
) -> anyhow::Result<Result<Settings, String>> {
    if !(1..=20).contains(&change.slots) {
        return Ok(Err("slots is 1 to 20".into()));
    }
    let model = change
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    if let Some(account) = change.account
        && let Err(why) = checked_account(state, owner, account, model.as_deref()).await?
    {
        return Ok(Err(why));
    }
    let excluded = match crate::proposals::clean_excluded_paths(&change.excluded_paths) {
        Ok(excluded) => excluded,
        Err(why) => return Ok(Err(why)),
    };
    if let Err(why) =
        crate::starting::from_grants(state, owner, &change.grants, Uuid::nil()).await?
    {
        return Ok(Err(why));
    }
    let settings: Settings = sqlx::query_as(
        "insert into autopilot_settings (graph_id, account, slots, model, grants, excluded_paths, digest, auto_approve) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) \
         on conflict (graph_id) do update set account = $2, slots = $3, model = $4, grants = $5, \
           excluded_paths = $6, digest = $7, auto_approve = $8, updated_at = now() \
         returning graph_id, account, slots, model, grants, excluded_paths, digest, auto_approve",
    )
    .bind(graph)
    .bind(change.account)
    .bind(change.slots)
    .bind(&model)
    .bind(serde_json::to_value(&change.grants)?)
    .bind(&excluded)
    .bind(change.digest)
    .bind(change.auto_approve)
    .fetch_one(&state.db)
    .await?;
    Ok(Ok(settings))
}

/// The account a run would hand over, checked against the model: a Claude account runs Claude's models, and an
/// endpoint one of its own. Gives the account and the model its sessions run on.
async fn checked_account(
    state: &AppState,
    owner: &str,
    account: Uuid,
    model: Option<&str>,
) -> anyhow::Result<Result<(CredentialRow, Option<String>), String>> {
    let Some(adapter) = state.agents.get(AGENT) else {
        return Ok(Err(format!("there's no agent called {AGENT}")));
    };
    let Some(row) = state
        .credentials
        .list(owner)
        .await?
        .into_iter()
        .find(|c| c.id == account)
    else {
        return Ok(Err("that isn't one of your accounts".into()));
    };
    let model =
        match crate::endpoint::chosen(&state.providers, owner, adapter.as_ref(), model).await? {
            Ok(model) => model,
            Err(why) => return Ok(Err(why)),
        };
    let endpoint = model
        .as_deref()
        .and_then(crate::endpoint::EndpointModel::parse);
    let fits = if row.kind == ENDPOINT {
        endpoint.is_some_and(|e| e.location == row.id.to_string())
    } else {
        row.kind == adapter.credential().kind && endpoint.is_none()
    };
    if !fits {
        return Ok(Err(format!(
            "{} can't run that model: autopilot runs on a Claude account with one of Claude's models (or the \
             default), or on one of your endpoints with one of its models",
            row.name
        )));
    }
    Ok(Ok((row, model)))
}

/// A graph's runs, newest first, at most `limit`.
pub async fn runs(db: &PgPool, graph: Uuid, limit: i64) -> sqlx::Result<Vec<Run>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where graph_id = $1 order by started_at desc limit $2"
    )))
    .bind(graph)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// One of the owner's runs.
pub async fn run(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Run>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where id = $1 and owner = $2"
    )))
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await
}

/// The runs going, on every graph.
pub async fn going(db: &PgPool) -> sqlx::Result<Vec<Run>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where stopped_at is null order by started_at"
    )))
    .fetch_all(db)
    .await
}

/// What a run started or woke, oldest first.
pub async fn run_sessions(db: &PgPool, run: Uuid) -> sqlx::Result<Vec<RunSession>> {
    sqlx::query_as(
        "select r.session_id, s.title, s.phase, s.deleted_at is not null as deleted, r.item_id, \
           i.title as item_title, r.woken, r.added_at, s.autopilot_run is not distinct from r.run_id as current, \
           r.told_to_wrap_up_at, r.wrapped_up_at, r.slot_seconds \
         from autopilot_run_sessions r join sessions s on s.id = r.session_id \
         left join work_items i on i.id = r.item_id \
         where r.run_id = $1 order by r.added_at, r.session_id",
    )
    .bind(run)
    .fetch_all(db)
    .await
}

/// Whether `run`'s groomer is still at it: not finished, parked, stopped or deleted. Once it has left off, what it
/// proposed waits in the owner's list like any proposal.
pub async fn grooming(db: &PgPool, run: &Run) -> sqlx::Result<bool> {
    let Some(groomer) = run.groomer else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "select exists (select 1 from sessions where id = $1 and deleted_at is null and finished_at is null \
           and phase not in ('parked', 'stopped'))",
    )
    .bind(groomer)
    .fetch_one(db)
    .await
}

/// Why a run couldn't start.
#[derive(Debug)]
pub enum StartError {
    Invalid(String),
    /// A run is going on the graph or the account already.
    Conflict(String),
    Failed(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for StartError {
    fn from(e: E) -> Self {
        StartError::Failed(e.into())
    }
}

/// How long a run goes for.
#[derive(Debug, Clone, Copy)]
pub enum Until {
    /// The time the owner wants the account back.
    Time(DateTime<Utc>),
    /// Until this item is done: the run starts only what it needs, for at most [`LONGEST`].
    Done(Uuid),
}

/// Starts a run on one of the owner's graphs with its settings, until a time or until an item is done.
pub async fn start(
    state: &AppState,
    owner: &str,
    graph: Uuid,
    until: Until,
) -> Result<Run, StartError> {
    let Some(settings) = settings(&state.db, owner, graph).await? else {
        return Err(StartError::Invalid("that isn't one of your graphs".into()));
    };
    let Some(account) = settings.account else {
        return Err(StartError::Invalid(
            "choose the account autopilot runs on first".into(),
        ));
    };
    let (row, _) = checked_account(state, owner, account, settings.model.as_deref())
        .await?
        .map_err(StartError::Invalid)?;
    let metered = pace::metered(&row.kind);
    if metered && pace::query_url(state).is_none() {
        return Err(StartError::Invalid(format!(
            "{} has usage windows, and autopilot paces a run by them through a metrics query API: the deployment has \
             none (telemetry.metricsQuery)",
            row.name
        )));
    }
    let now = Utc::now();
    let (ends_at, target) = match until {
        Until::Time(at) => (at, None),
        Until::Done(item) => {
            let needs = crate::work::needs(&state.db, owner, graph, item).await?;
            if needs.is_none_or(|needs| needs.is_empty()) {
                return Err(StartError::Invalid(
                    "a run can only aim at an item of this graph that isn't done or dropped".into(),
                ));
            }
            (now + LONGEST, Some(item))
        }
    };
    if ends_at > now + LONGEST {
        return Err(StartError::Invalid("a run goes for at most a week".into()));
    }
    let ends_at = if metered {
        let (resets_at, held) = pace::five_hour_reset(&state.db, account, now).await?;
        if target.is_some() {
            pace::latest_end(now, resets_at, ends_at)
        } else {
            pace::snap_held(now, resets_at, &held, ends_at)
        }
    } else {
        ends_at
    };
    if ends_at <= now + SOONEST {
        return Err(StartError::Invalid(format!(
            "the end has to be more than {} minutes away: that's when the run starts nothing more and its sessions \
             wrap up",
            DRAIN.num_minutes()
        )));
    }
    if ends_at > now + LONGEST {
        return Err(StartError::Invalid("a run goes for at most a week".into()));
    }
    let inserted = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into autopilot_runs (id, graph_id, owner, account, ends_at, target, quota_at_start, auto_approve) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) returning {RUN_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(graph)
    .bind(owner)
    .bind(account)
    .bind(ends_at)
    .bind(target)
    .bind(quota_snapshot(&state.db, account, now).await?)
    .bind(settings.auto_approve)
    .fetch_one(&state.db)
    .await;
    match inserted {
        Ok(run) => Ok(run),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            let what = if e.constraint() == Some("autopilot_runs_one_per_account") {
                "that account"
            } else {
                "this graph"
            };
            Err(StartError::Conflict(format!(
                "a run is going on {what} already; stop it first"
            )))
        }
        Err(e) => Err(e.into()),
    }
}

/// Stops a run that's going: it starts nothing more. With `release`, its sessions carry on as ordinary sessions, no
/// longer held to it; otherwise they're parked now and held, as at its end. Says whether it stopped it. It waits for a
/// pass that's filling slots, so a session that pass starts or wakes is the run's when it stops.
pub async fn stop(
    state: &AppState,
    run: &Run,
    reason: &str,
    release: bool,
) -> anyhow::Result<bool> {
    let _run = lock_run(&LOCKS, &state.db, run.id).await?;
    stop_locked(state, run, reason, release).await
}

/// [`stop`], under the run's lock.
async fn stop_locked(
    state: &AppState,
    run: &Run,
    reason: &str,
    release: bool,
) -> anyhow::Result<bool> {
    let stopped: Option<Run> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update autopilot_runs set stopped_at = now(), stop_reason = coalesce(stop_reason, $2), released = $3, \
           quota_at_stop = $4 \
         where id = $1 and stopped_at is null returning {RUN_COLUMNS}"
    )))
    .bind(run.id)
    .bind(reason)
    .bind(release)
    .bind(quota_snapshot(&state.db, run.account, Utc::now()).await?)
    .fetch_optional(&state.db)
    .await?;
    let Some(stopped) = stopped else {
        return Ok(false);
    };
    tracing::info!(run = %run.id, graph = %run.graph_id, reason, release, "an autopilot run stopped");
    trace_run(state, &stopped).await;
    pace::forget(run.id);
    if release {
        sqlx::query("update sessions set autopilot_run = null where autopilot_run = $1")
            .bind(run.id)
            .execute(&state.db)
            .await?;
        return Ok(true);
    }
    let sessions: Vec<Uuid> = sqlx::query_scalar(
        "select id from sessions where autopilot_run = $1 and deleted_at is null",
    )
    .bind(run.id)
    .fetch_all(&state.db)
    .await?;
    // A usage limit's reset doesn't carry a held session on.
    for id in sessions {
        state.hub.drop_limit(id).await;
    }
    park_held(state).await;
    Ok(true)
}

/// Writes a run that stopped as a span from its start (#487): the root of its own trace, with the context the sessions
/// it started link to, and what it did with each of its sessions as events.
async fn trace_run(state: &AppState, run: &Run) {
    if !state.traces.on() {
        return;
    }
    let sessions = run_sessions(&state.db, run.id).await.unwrap_or_else(|e| {
        tracing::warn!(run = %run.id, error = %e, "listing a run's sessions for its span");
        Vec::new()
    });
    state.traces.write(run_span(run, &sessions));
}

/// [`trace_run`]'s span, for `run` that stopped and the sessions it started or woke.
pub fn run_span(run: &Run, sessions: &[RunSession]) -> crate::traces::Written {
    let mut span = crate::traces::Written::new(
        "sloppod.autopilot.run",
        run.started_at,
        run.stopped_at.unwrap_or_else(Utc::now),
    )
    .attribute("sloppod.autopilot.run.id", run.id.to_string())
    .attribute("sloppod.autopilot.graph.id", run.graph_id.to_string())
    .attribute("sloppod.autopilot.owner", run.owner.clone())
    .attribute("sloppod.credential.id", run.account.to_string())
    .attribute("sloppod.autopilot.ends_at", run.ends_at.to_rfc3339())
    .attribute(
        "sloppod.autopilot.end",
        run.stop_reason.clone().unwrap_or_default(),
    )
    .attribute("sloppod.autopilot.released", run.released)
    .attribute("sloppod.autopilot.sessions", sessions.len() as i64);
    span.context = Some(crate::traces::autopilot_run(run.id));
    if let Some(target) = run.target {
        span = span.attribute("sloppod.autopilot.target", target.to_string());
    }
    if let Some(at) = run.stop_requested_at {
        span.events
            .push(("sloppod.autopilot.stop_requested", at, Vec::new()));
    }
    for session in sessions {
        let id = KeyValue::new("sloppod.session.id", session.session_id.to_string());
        let mut added = vec![
            id.clone(),
            KeyValue::new("sloppod.autopilot.woken", session.woken),
        ];
        if let Some(item) = session.item_id {
            added.push(KeyValue::new("sloppod.work_item", item.to_string()));
        }
        span.events
            .push(("sloppod.autopilot.session", session.added_at, added));
        if let Some(at) = session.told_to_wrap_up_at {
            span.events
                .push(("sloppod.autopilot.told_to_wrap_up", at, vec![id.clone()]));
        }
        if let Some(at) = session.wrapped_up_at {
            span.events
                .push(("sloppod.autopilot.wrapped_up", at, vec![id]));
        }
    }
    span.events.sort_by_key(|(_, at, _)| *at);
    span
}

/// Stops a run that's going by wrapping its sessions up (ADR 32): it starts nothing more, its sessions are told to wrap
/// up now, and it ends [`DRAIN`] from now (or at its own end, if that's sooner), parking and holding them as at its
/// end. Says whether it was going.
pub async fn wind_down(db: &PgPool, run: Uuid) -> sqlx::Result<bool> {
    let _run = lock_run(&LOCKS, db, run).await?;
    wind_down_locked(db, run, "stopped").await
}

/// [`wind_down`], under the run's lock, ending with `reason`.
async fn wind_down_locked(db: &PgPool, run: Uuid, reason: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update autopilot_runs set stop_requested_at = coalesce(stop_requested_at, now()), \
           stop_reason = coalesce(stop_reason, $3), ends_at = least(ends_at, now() + $2) \
         where id = $1 and stopped_at is null",
    )
    .bind(run)
    .bind(DRAIN)
    .bind(reason)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// Gives a session a run took over back to the run it was held to before, with the model grants it had then
/// (`models`, as [`hand_over`] gives them), as a wake that failed leaves it: held, so the run picks it again at its
/// next pass. Unless something else took it meanwhile, e.g. the owner waking it.
async fn unhold(
    db: &PgPool,
    run: Uuid,
    session: Uuid,
    before: Option<Uuid>,
    models: &[(Uuid, Value)],
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let given_back =
        sqlx::query("update sessions set autopilot_run = $3 where id = $1 and autopilot_run = $2")
            .bind(session)
            .bind(run)
            .bind(before)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if given_back > 0 {
        sqlx::query("delete from autopilot_run_sessions where run_id = $1 and session_id = $2")
            .bind(run)
            .bind(session)
            .execute(&mut *tx)
            .await?;
        for (grant, params) in models {
            sqlx::query("update session_grants set params = $3 where id = $2 and session_id = $1")
                .bind(session)
                .bind(grant)
                .bind(params)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await
}

/// Moves a held session's model grant onto the account of the run that takes it over, so it spends what the owner
/// handed over to that run. Only between Claude accounts, which [`pick`] keeps it to. Gives the grants as they were.
async fn hand_over(db: &PgPool, session: Uuid, account: Uuid) -> sqlx::Result<Vec<(Uuid, Value)>> {
    sqlx::query_as(
        "update session_grants g set params = jsonb_set(g.params, '{credentials}', $2) \
         from session_grants old where old.id = g.id and g.session_id = $1 and g.capability = 'model' \
         returning g.id, old.params",
    )
    .bind(session)
    .bind(json!([account.to_string()]))
    .fetch_all(db)
    .await
}

/// How many of a run's slots are taken: its sessions that aren't parked, stopped or deleted.
pub async fn slots_taken(db: &PgPool, run: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "select count(*) from sessions where autopilot_run = $1 and deleted_at is null \
         and phase not in ('parked', 'stopped')",
    )
    .bind(run)
    .fetch_one(db)
    .await
}

/// What a run does with a free slot.
#[derive(Debug)]
pub enum Pick {
    /// Wake a session held after an earlier run on the graph, on the account it was held from.
    Wake {
        session: Uuid,
        account: Uuid,
    },
    /// Start a session for a ready unattended item.
    Start(Box<crate::work::Item>),
    Nothing,
}

/// What a run does with its next free slot: wake the oldest session an earlier run on the graph left held, or failing
/// that, start the first ready item marked unattended, by frontier rank, that it hasn't started or seen wrapped up
/// already: wrapped-up items first. A held session that wrapped up has handed its item back, and isn't woken unless
/// it holds an item again, e.g. once the owner undid the wrap-up. A run aimed at an item only wakes and starts for what
/// that item needs: a held session linked to one of those, and those items.
pub async fn pick(db: &PgPool, run: &Run) -> sqlx::Result<Pick> {
    let needed: Option<Vec<Uuid>> = match run.target {
        Some(target) => Some(
            crate::work::needs(db, &run.owner, run.graph_id, target)
                .await?
                .unwrap_or_default()
                .into_iter()
                .map(|item| item.id)
                .collect(),
        ),
        None => None,
    };
    // Only one held from the same account, or from another Claude account when this run is on one: a session's
    // model stays as it is, and one on an endpoint can't move to another account. The rest wait for the owner.
    let held: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select s.id, r.account from sessions s join autopilot_runs r on r.id = s.autopilot_run \
         where r.graph_id = $1 and r.stopped_at is not null and s.phase = 'parked' and s.deleted_at is null \
           and s.settled_at is null \
           and not exists (select 1 from autopilot_runs d where d.digest_session = s.id) \
           and not (exists (select 1 from autopilot_run_sessions x where x.run_id = r.id and x.session_id = s.id \
             and x.wrapped_up_at is not null) \
             and not exists (select 1 from work_links l where l.kind = 'session' and l.target = s.id::text \
               and l.status = 'open')) \
           and (r.account = $2 or (exists (select 1 from credentials c where c.id = r.account and c.kind = 'claude') \
             and exists (select 1 from credentials c where c.id = $2 and c.kind = 'claude'))) \
           and ($3::uuid[] is null or exists (select 1 from work_links l where l.kind = 'session' \
             and l.target = s.id::text and l.status = 'open' and l.item_id = any($3))) \
         order by s.created_at limit 1",
    )
    .bind(run.graph_id)
    .bind(run.account)
    .bind(&needed)
    .fetch_optional(db)
    .await?;
    if let Some((session, account)) = held {
        return Ok(Pick::Wake { session, account });
    }
    let started: Vec<Uuid> = sqlx::query_scalar(
        "select item_id from autopilot_run_sessions where run_id = $1 and item_id is not null",
    )
    .bind(run.id)
    .fetch_all(db)
    .await?;
    let ready: Vec<crate::work::Item> = crate::work::frontier(db, &run.owner, run.graph_id)
        .await?
        .unwrap_or_default()
        .into_iter()
        .filter(|item| {
            item.unattended
                && needed
                    .as_ref()
                    .is_none_or(|needed| needed.contains(&item.id))
                && !started.contains(&item.id)
                && item.wrap_up().is_none_or(|w| w.run_id != Some(run.id))
        })
        .collect();
    // Work handed back unfinished carries on before anything new starts.
    let first = match ready.iter().position(|item| item.wrapped_up.is_some()) {
        Some(at) => ready.into_iter().nth(at),
        None => ready.into_iter().next(),
    };
    Ok(first.map_or(Pick::Nothing, |item| Pick::Start(Box::new(item))))
}

/// An item an aimed run needs and can't start, when it finds nothing it may start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub item_id: Uuid,
    pub title: String,
    /// `owner` for one they have to mark unattended or finish (or start again, once this run has started it), or
    /// `session` for one active under a session, which moves it, or `time` for one only a time blocker holds
    /// (ADR 30), which lets it go at `until`.
    pub on: String,
    pub session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
}

/// What a run that finds nothing it may start waits on: for an aimed run, the open items its target needs that it
/// won't start, those active under a session, and those only a time blocker holds. A parent with open parts waits on
/// those instead. Nothing for a run until a time, which has no list of what it needs.
pub async fn waiting_on(db: &PgPool, run: &Run) -> sqlx::Result<Vec<Waiting>> {
    let Some(target) = run.target else {
        return Ok(Vec::new());
    };
    let needs = crate::work::needs(db, &run.owner, run.graph_id, target)
        .await?
        .unwrap_or_default();
    let started: Vec<Uuid> = sqlx::query_scalar(
        "select item_id from autopilot_run_sessions where run_id = $1 and item_id is not null",
    )
    .bind(run.id)
    .fetch_all(db)
    .await?;
    let mut waiting = Vec::new();
    for item in &needs {
        let has_parts = needs.iter().any(|part| part.parent_id == Some(item.id));
        let wait = |on: &str, session_id| Waiting {
            item_id: item.id,
            title: item.title.clone(),
            on: on.into(),
            session_id,
            until: None,
        };
        match item.state.as_str() {
            "active" => {
                let session = item
                    .links
                    .iter()
                    .find(|l| l.kind == "session" && l.status == "open")
                    .and_then(|l| l.target.parse().ok());
                waiting.push(wait("session", session));
            }
            "open" if has_parts => {}
            "open"
                if !item.unattended
                    || started.contains(&item.id)
                    || item.wrap_up().is_some_and(|w| w.run_id == Some(run.id)) =>
            {
                waiting.push(wait("owner", None));
            }
            "open" if item.waits_only_until.is_some() => waiting.push(Waiting {
                until: item.waits_only_until,
                ..wait("time", None)
            }),
            _ => {}
        }
    }
    Ok(waiting)
}

/// Whether anything of a run's own can still move it: a session of its holding a slot, or parked with an item it's on,
/// an open pull request or a pending proposal of any session it started or woke, or its groomer still at it.
pub async fn moving(db: &PgPool, run: &Run) -> sqlx::Result<bool> {
    Ok(db::run_moving(db, run.id).await? || grooming(db, run).await?)
}

/// Records that a pass with a free slot found nothing for `run` to start, and what it waits on. An aimed run that
/// nothing of its own can move is stuck: since now, unless it was already, waiting on the same. A time blocker that lets
/// an item go before the run ends moves it too. Says whether it has been stuck for [`STUCK_FOR`], and is to end.
pub async fn nothing_ready(
    db: &PgPool,
    run: &Run,
    now: DateTime<Utc>,
) -> sqlx::Result<(Vec<Waiting>, bool)> {
    let waiting = waiting_on(db, run).await?;
    let in_time = waiting
        .iter()
        .any(|w| w.until.is_some_and(|until| until < run.ends_at));
    let stuck = run.target.is_some() && !in_time && !moving(db, run).await?;
    let since: Option<DateTime<Utc>> = sqlx::query_scalar(
        "update autopilot_runs set \
           stuck_since = case when not $3 then null \
             when stuck_since is not null and waiting_on = $2 then stuck_since else $4 end, \
           waiting_on = $2 \
         where id = $1 returning stuck_since",
    )
    .bind(run.id)
    .bind(sqlx::types::Json(&waiting))
    .bind(stuck)
    .bind(now)
    .fetch_optional(db)
    .await?
    .flatten();
    let due = since.is_some_and(|since| now - since >= STUCK_FOR);
    Ok((waiting, due))
}

/// How many of a run's `slots` are taken now; one taken moves the run ([`moved`]), and all of them taken leaves what
/// it waited on for a free one out of date.
pub async fn taken_now(db: &PgPool, run: Uuid, slots: i32) -> sqlx::Result<i64> {
    let taken = slots_taken(db, run).await?;
    if taken > 0 {
        moved(db, run, taken >= i64::from(slots)).await?;
    }
    Ok(taken)
}

/// Records that something of `run`'s moved it: a session it started or woke, or one holding a slot. With `waiting_done`
/// (it started or woke one, or its slots are full), what it waited on for a free slot is out of date too.
pub async fn moved(db: &PgPool, run: Uuid, waiting_done: bool) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_runs set stuck_since = null, \
           waiting_on = case when $2 then null else waiting_on end \
         where id = $1 and (stuck_since is not null or ($2 and waiting_on is not null))",
    )
    .bind(run)
    .bind(waiting_done)
    .execute(db)
    .await?;
    Ok(())
}

/// The first message of a session a run starts for `item`: the item, and that nobody is there to answer.
pub fn first_message(
    item: &crate::work::Item,
    graph: &str,
    auto_approve: bool,
    excluded: &[String],
) -> String {
    let mut text = format!("Work on \"{}\".\n\n", item.title);
    if !item.description.trim().is_empty() {
        text.push_str(&format!("{}\n\n", item.description.trim()));
    }
    let links: Vec<String> = item
        .links
        .iter()
        .filter(|l| l.kind == "issue" || l.kind == "pull_request")
        .map(|l| format!("- {} {} ({})", l.kind.replace('_', " "), l.target, l.role))
        .collect();
    if !links.is_empty() {
        text.push_str(&format!("It links:\n{}\n\n", links.join("\n")));
    }
    if let Some(wrap_up) = item.wrap_up() {
        let from = match (&wrap_up.repo, &wrap_up.branch) {
            (Some(repo), Some(branch)) => format!(
                " Its work so far is on `{branch}` in {repo}: carry on from there on your own branch (e.g. `git fetch \
                 origin {branch}` and `git reset --hard FETCH_HEAD` before you change anything)."
            ),
            _ => String::new(),
        };
        text.push_str(&format!(
            "An earlier session ({}) worked on this and wrapped it up unfinished.{from} It left this note:\n\n{}\n\n\
             Its history has more, if you need it (`sessions_read`).\n\n",
            wrap_up.session_id,
            wrap_up.note.trim()
        ));
    }
    let approved = if !auto_approve {
        " and then waits for the user to approve it".to_owned()
    } else if excluded.is_empty() {
        ", approved for you once that passes, and merges by itself when its checks pass".to_owned()
    } else {
        format!(
            ", approved for you once that passes, and merges by itself when its checks pass, unless it touches {}, \
             which waits for the user",
            excluded
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    text.push_str(&format!(
        "Autopilot started this session for the item (id {}), from the graph `{graph}`, while the user is away: \
         nobody is there to answer. If it needs a decision only they can make, don't ask or wait: hand it back as \
         your instructions on unattended items say. Each pull request or stack you propose is reviewed{approved}. \
         Once your work is proposed and nothing is left, stop: an idle session is parked, and news to act on (failing \
         checks, review findings) wakes it.",
        item.id
    ));
    text
}

/// Starts a session for `item` on `run`, as clicking a ready item would: its repository, the built-ins on by default,
/// the settings' grants and `track` on the graph, with review required and a model grant naming only the run's account.
async fn start_for(
    state: &AppState,
    run: &Run,
    settings: &Settings,
    item: &crate::work::Item,
) -> anyhow::Result<Uuid> {
    let graph_name = graph_name(state, run).await?;
    let prompt = first_message(
        item,
        &graph_name,
        run.auto_approve,
        &settings.excluded_paths,
    );
    launch(
        state,
        run,
        settings,
        Launch {
            id: Uuid::new_v4(),
            repos: Repos::Of(item),
            prompt: &prompt,
            title: &item.title,
            level: "track",
            work_item: Some(item.id),
            run: Some(RunStart {
                id: run.id,
                excluded_paths: settings.excluded_paths.clone(),
                auto_approve: run.auto_approve,
            }),
        },
    )
    .await
}

async fn graph_name(state: &AppState, run: &Run) -> sqlx::Result<String> {
    Ok(crate::work::graph(&state.db, &run.owner, run.graph_id)
        .await?
        .map(|g| g.name)
        .unwrap_or_default())
}

/// What a grooming session gets ready among what an aimed run needs: the open items that aren't marked unattended,
/// which hold the run up. One that's active is someone's already.
pub fn to_groom(needs: &[crate::work::Item]) -> Vec<&crate::work::Item> {
    needs
        .iter()
        .filter(|item| !item.unattended && item.state == "open")
        .collect()
}

/// The first message of the session that grooms `items` for a run aimed at `target`: get each ready to run without
/// the owner, and propose marking it, which only the owner approves (ADR 30).
pub fn grooming_message(
    target: &crate::work::Item,
    items: &[&crate::work::Item],
    graph: &str,
) -> String {
    let list: Vec<String> = items
        .iter()
        .map(|item| format!("- {} {}", item.id, item.title))
        .collect();
    format!(
        "Groom what \"{}\" needs, so autopilot can run it.\n\n\
         The user started an autopilot run aimed at \"{}\" (id {}) in the graph `{graph}`. The run works through what \
         the item needs, on the same account as this session, but only starts items marked `unattended`, and these \
         aren't, so they hold it up:\n{}\n\n\
         Get each ready to run without the user. Read it (`list_work` with `view: \"item\"`), what it links, and the \
         code and ADRs it touches. Make its description say what done looks like (`edit_item`), and split one that's \
         too big for one session into parts (`add_item` with `parent_id`, and `split: true` for its first part). Ask \
         the user the decisions only they can make (`ask_user`, a few questions at a time), and write their answers into the description. Once nothing in \
         an item waits on them, propose marking it (`propose_work_plan` with `mark_unattended`): the run starts it as \
         soon as they approve. Don't edit an item after proposing its mark, since a changed description clears the \
         mark and the proposal is refused. Take the items in the order listed, each after what it waits on, which is \
         the order the run can finish them in.\n\n\
         The parts you split an item into are needed too, and start unmarked: groom them as well and propose their \
         marks, since the run starts parts and their parent is done once they are, so it's the parts that need the \
         mark. The same goes for any item you add that one of these waits on.\n\n\
         Don't link this session to the items or work on them yourself: a linked item is claimed, and the run \
         wouldn't start it. Before you stop, look at the target and what it waits on again (`list_work`), for \
         anything it needs that's open and neither marked nor proposed. Once every one is proposed, or waits only on \
         the user's answers, stop.",
        target.title,
        target.title,
        target.id,
        list.join("\n"),
    )
}

/// Starts the session that grooms what `run`'s target needs that isn't marked unattended, on the run's account, and
/// records it on the run. Not one of the run's sessions: it holds no slot and has no standing approval. `None` when
/// nothing needs grooming.
pub async fn groom(state: &AppState, run: &Run) -> anyhow::Result<Option<Uuid>> {
    let Some(target) = run.target else {
        return Ok(None);
    };
    let settings = settings(&state.db, &run.owner, run.graph_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the graph is gone"))?;
    let needs = crate::work::needs(&state.db, &run.owner, run.graph_id, target)
        .await?
        .unwrap_or_default();
    let items = to_groom(&needs);
    let Some(target) = needs.iter().find(|item| item.id == target) else {
        return Ok(None);
    };
    if items.is_empty() {
        return Ok(None);
    }
    let prompt = grooming_message(target, &items, &graph_name(state, run).await?);
    let id = launch(
        state,
        run,
        &settings,
        Launch {
            id: Uuid::new_v4(),
            repos: Repos::Of(target),
            prompt: &prompt,
            title: &format!("Groom what {} needs", target.title),
            level: "plan",
            work_item: None,
            run: None,
        },
    )
    .await?;
    sqlx::query("update autopilot_runs set groomer = $2 where id = $1")
        .bind(run.id)
        .bind(id)
        .execute(&state.db)
        .await?;
    Ok(Some(id))
}

/// A session [`launch`] starts on a run's account.
struct Launch<'a> {
    /// The repositories it starts with.
    repos: Repos<'a>,
    prompt: &'a str,
    title: &'a str,
    /// Its `work` grant's level on the graph.
    level: &'a str,
    /// The item it claims.
    work_item: Option<Uuid>,
    /// The run it's held to, with the run's standing approval.
    run: Option<RunStart>,
    /// Its id, chosen ahead so what it is can be recorded before its pod connects.
    id: Uuid,
}

/// The repositories a session [`launch`] starts on a run's account starts with: its writable checkout is the first.
enum Repos<'a> {
    /// The first of an item's repositories that's accessible, as clicking it would start with.
    Of(&'a crate::work::Item),
    /// Those of these that are accessible.
    These(&'a [String]),
}

/// Starts a session on `run`'s account and the settings' model, with the repository of the item it's about, the
/// built-ins on by default, the settings' grants and `work` on the graph, and review required.
async fn launch(
    state: &AppState,
    run: &Run,
    settings: &Settings,
    new: Launch<'_>,
) -> anyhow::Result<Uuid> {
    let owner = run.owner.as_str();
    let adapter = state
        .agents
        .get(AGENT)
        .ok_or_else(|| anyhow::anyhow!("there's no agent called {AGENT}"))?
        .clone();
    let (_, model) = checked_account(state, owner, run.account, settings.model.as_deref())
        .await?
        .map_err(anyhow::Error::msg)?;
    let (wanted, first_only, of) = match new.repos {
        Repos::Of(item) => {
            let graph_items = crate::work::graph_items(&state.db, owner, run.graph_id)
                .await?
                .unwrap_or_default();
            let wanted = crate::starting::item_repos(item, &graph_items)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (wanted, true, format!("item {}", item.id))
        }
        Repos::These(wanted) => (wanted.to_vec(), false, format!("run {}", run.id)),
    };
    // The repositories the settings grant with a token of the owner's, or that a bot of theirs reaches on a Forgejo,
    // which don't need the App.
    let mut extra = settings.starting_grants();
    let by_app = |g: &StartingGrant| {
        g.capability.trim() == capability::REPO
            && g.credential.is_none()
            && !g.params["repo"]
                .as_str()
                .is_some_and(|repo| is_hosted(repo.trim()))
    };
    let mut by_token: Vec<String> = extra
        .iter()
        .filter(|g| g.capability.trim() == capability::REPO && g.credential.is_some())
        .filter_map(|g| g.params["repo"].as_str().map(|r| r.trim().to_owned()))
        .collect();
    by_token.extend(state.credentials.bot_repos(owner).await?);
    // Only what the App has to reach needs listing, so a failed listing doesn't hold up the rest.
    let listing =
        if wanted.iter().all(|w| find_repo(&by_token, w).is_some()) && !extra.iter().any(by_app) {
            Ok(Vec::new())
        } else {
            crate::starting::accessible_repos(state, owner).await
        };
    let app_down = listing.is_err();
    let repos = starting_repos(listing, &by_token, &wanted, first_only, &of)?;
    // Started on a token while the App's listing fails: the settings' repositories through the App are left out, since
    // checking them would list again.
    if app_down {
        extra.retain(|g| !by_app(g));
    }
    let wanted = starting_set(
        &repos,
        &crate::starting::on_by_default(&crate::starting::offered(state, owner).await?),
        &extra,
        run.graph_id,
        new.level,
    );
    let id = new.id;
    let crate::starting::Starting {
        mut grants,
        repo,
        adoptions,
    } = crate::starting::from_grants(state, owner, &wanted, id)
        .await?
        .map_err(anyhow::Error::msg)?;
    let inference = adapter.inference_capability();
    grants.retain(|g| g.capability != inference);
    if model
        .as_deref()
        .and_then(crate::endpoint::EndpointModel::parse)
        .is_none()
    {
        grants.push(Grant::new(
            &inference,
            json!({"credentials": [run.account.to_string()]}),
        ));
    }
    crate::definitions::add_adopted(&state.db, owner, &adoptions)
        .await?
        .map_err(anyhow::Error::msg)?;
    lifecycle::start_session(
        state,
        id,
        lifecycle::NewSession {
            owner,
            prompt: new.prompt,
            title: new.title,
            custom_title: true,
            agent: AGENT,
            model: model.as_deref(),
            review: ReviewPolicy::Required,
            repo: repo.as_deref(),
            grants: &grants,
            parent: None,
            workspace_copied_from: None,
            work_item: new.work_item,
            run: new.run,
            // Its turns link to the run's span, written when the run stops.
            started_from: crate::traces::traceparent_of(&crate::traces::autopilot_run(run.id)),
            images: &[],
            uploads: &[],
            requested_at: None,
            tags: &[],
        },
    )
    .await?;
    Ok(id)
}

/// The repositories a session [`launch`] starts for `of` starts with: those of `wanted` the settings grant with a token
/// (`by_token`) or the GitHub App's `listing` has, or only the first of them with `first_only`. A failed listing starts
/// nothing, unless a token reaches one of them, so the next pass tries again rather than start the session without its
/// repository; wanting some and reaching none starts it without, and says so.
fn starting_repos(
    listing: anyhow::Result<Vec<String>>,
    by_token: &[String],
    wanted: &[String],
    first_only: bool,
    of: &str,
) -> anyhow::Result<Vec<String>> {
    let accessible = match listing {
        Ok(accessible) => accessible,
        Err(e) if wanted.iter().any(|w| find_repo(by_token, w).is_some()) => {
            tracing::warn!(of, error = %format!("{e:#}"), "an autopilot session starts with only the repositories tokens reach");
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    let mut repos = wanted.iter().filter_map(|wanted| {
        find_repo(&accessible, wanted)
            .or_else(|| find_repo(by_token, wanted))
            .cloned()
    });
    let repos: Vec<String> = if first_only {
        repos.next().into_iter().collect()
    } else {
        repos.collect()
    };
    if repos.is_empty() && !wanted.is_empty() {
        tracing::warn!(
            of,
            wanted = %wanted.join(", "),
            "an autopilot session starts without a repository: neither the GitHub App nor a token reaches any it wants"
        );
    }
    Ok(repos)
}

/// A run's session's starting set: its repositories (as the settings grant them, if they do), the built-ins on by default, the settings' grants (less any
/// for the same repository or this graph), and `work` on the graph at `level`.
fn starting_set(
    repos: &[String],
    built_ins: &[&str],
    extra: &[StartingGrant],
    graph: Uuid,
    level: &str,
) -> Vec<StartingGrant> {
    let mut wanted: Vec<StartingGrant> = Vec::new();
    for repo in repos {
        // The settings' grant for the same repository, with its credential and branches, as GitHub spells it.
        let configured = extra.iter().find(|g| {
            g.capability.trim() == capability::REPO
                && g.params["repo"]
                    .as_str()
                    .is_some_and(|b| sloppod_contracts::same_repo(repo, b.trim()))
        });
        let mut params = configured.map_or_else(|| json!({}), |g| g.params.clone());
        params["repo"] = json!(repo);
        wanted.push(StartingGrant {
            capability: capability::REPO.into(),
            params,
            credential: configured.and_then(|g| g.credential.clone()),
        });
    }
    wanted.extend(built_ins.iter().map(|c| StartingGrant {
        capability: (*c).into(),
        params: Value::Null,
        credential: None,
    }));
    let graph = graph.to_string();
    wanted.extend(
        extra
            .iter()
            .filter(|g| {
                let same_repo = g.capability.trim() == capability::REPO
                    && g.params["repo"].as_str().is_some_and(|b| {
                        repos
                            .iter()
                            .any(|a| sloppod_contracts::same_repo(a, b.trim()))
                    });
                let same_graph =
                    g.capability == capability::WORK && g.params["graph"].as_str() == Some(&graph);
                !same_repo && !same_graph
            })
            .cloned(),
    );
    wanted.push(StartingGrant {
        capability: capability::WORK.into(),
        params: json!({"graph": graph, "level": level}),
        credential: None,
    });
    wanted
}

/// Parks a run's sessions that have been idle for [`IDLE_AFTER`], whatever they wait for, so they give up their slot.
async fn park_idle(state: &AppState, run: &Run) {
    let quiet_since = Utc::now() - IDLE_AFTER;
    let idle: Vec<Uuid> = match sqlx::query_scalar(
        "select id from sessions where autopilot_run = $1 and phase = 'idle' and deleted_at is null \
         and active_at <= $2",
    )
    .bind(run.id)
    .bind(quiet_since)
    .fetch_all(&state.db)
    .await
    {
        Ok(idle) => idle,
        Err(e) => {
            tracing::warn!(run = %run.id, error = %e, "listing a run's idle sessions");
            return;
        }
    };
    // Every replica goes over every run, whichever takes its pass, and each parks the sessions it owns (ADR 38).
    for id in state.hub.owned(idle, |id| *id).await {
        let Ok(Some(session)) = db::get_session(&state.db, id).await else {
            continue;
        };
        // Parked as idle, a session whose turn ended at its usage limit unnoticed would never wake to finish its item.
        match limits::missed(state, &session).await {
            Ok(Some(until)) => {
                tracing::info!(session = %id, run = %run.id, %until, "an idle autopilot session ended at its usage limit");
                state.hub.wait_for_limit(id, until).await;
                if until <= Utc::now() {
                    continue;
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "not parking an idle autopilot session whose transcript can't be read");
                continue;
            }
        }
        match lifecycle::park_quiet(state, &session, "autopilot_idle").await {
            Ok(true) => {
                tracing::info!(session = %id, run = %run.id, "parked an idle autopilot session")
            }
            Ok(false) => {}
            Err(e) => {
                tracing::info!(session = %id, error = %e, "not parking an idle autopilot session now")
            }
        }
    }
}

/// Fills a run's free slots: wakes what earlier runs left held, then starts sessions for ready unattended items. What
/// it measured, decided and did is recorded however it ends.
async fn fill(state: &AppState, run: &Run) -> anyhow::Result<()> {
    let Some(settings) = settings(&state.db, &run.owner, run.graph_id).await? else {
        return Ok(());
    };
    let mut pass = pace::Pass {
        slots: i64::from(settings.slots),
        ..Default::default()
    };
    let filled = fill_slots(state, run, &settings, &mut pass).await;
    if let Err(e) = &filled {
        pass.error = Some(format!("{e:#}"));
    }
    pace::record(state, run, pass).await;
    filled
}

async fn fill_slots(
    state: &AppState,
    run: &Run,
    settings: &Settings,
    pass: &mut pace::Pass,
) -> anyhow::Result<()> {
    // Before anything that can end the pass early, so a session holding a slot resets the stuck clock whatever else.
    let taken = taken_now(&state.db, run.id, settings.slots).await?;
    let measure = match pace::measure(state, run).await? {
        Ok(measure) => measure,
        Err(why) => {
            tracing::warn!(run = %run.id, why, "not starting sessions for an autopilot run");
            pass.unmeasurable(taken, why);
            return Ok(());
        }
    };
    pass.measure = measure.clone();
    loop {
        // Starting and waking take a while: the run may have started draining meanwhile. Stopping it waits for the
        // pass, so it can't stop in between this and what follows.
        if !still_starting(&state.db, run.id).await? {
            return Ok(());
        }
        let taken = taken_now(&state.db, run.id, settings.slots).await?;
        // A paced run decides with its slots full too, so what it shows is how it stands now.
        if let Some(measure) = &measure {
            let last_added = pace::last_added(&state.db, run.id).await?;
            let decided = pace::decide(
                &pace::Measure {
                    now: Utc::now(),
                    ..measure.clone()
                },
                i64::from(settings.slots),
                taken,
                last_added,
                run.ends_at,
            );
            let waiting = decided.waiting.is_some();
            let spent = decided.spent;
            pass.decisions.push(pace::Decision {
                taken,
                last_added,
                pace: decided,
            });
            if spent {
                stop_locked(state, run, "spent", false).await?;
                pass.ended = true;
                tracing::info!(run = %run.id, "an autopilot run ended early: its last window has nothing to start");
                return Ok(());
            }
            if waiting {
                return Ok(());
            }
        } else if taken >= i64::from(settings.slots) {
            return Ok(());
        }
        match pick(&state.db, run).await? {
            Pick::Wake {
                session: id,
                account,
            } => {
                let before = hold(&state.db, run.id, id, None, true).await?;
                let models = if account == run.account {
                    Vec::new()
                } else {
                    hand_over(&state.db, id, run.account).await?
                };
                let Some(session) = db::get_session(&state.db, id).await? else {
                    continue;
                };
                // Waking it can fail for the moment: it's held as it was, and picked again at the next pass.
                if let Err(e) =
                    lifecycle::wake(state, &session, "an autopilot run took it over").await
                {
                    tracing::warn!(session = %id, run = %run.id, error = %e, "waking a held session");
                    pass.error = Some(format!("waking session {id}: {e:#}"));
                    unhold(&state.db, run.id, id, before, &models).await?;
                    return Ok(());
                }
                pass.woken.push(id);
                // Only once it's woken, so a failed wake leaves nothing behind; until then its proposals wait.
                approve_woken(
                    &state.db,
                    &run.owner,
                    id,
                    &RunStart {
                        id: run.id,
                        excluded_paths: settings.excluded_paths.clone(),
                        auto_approve: run.auto_approve,
                    },
                )
                .await?;
            }
            Pick::Start(item) => {
                // A failure is tried again at the next pass, unless the session was started, which the run records.
                let id = start_for(state, run, settings, &item).await?;
                tracing::info!(session = %id, item = %item.id, run = %run.id, "autopilot started a session");
                pass.started.push((id, item.id));
            }
            Pick::Nothing => {
                let (waiting, due) = nothing_ready(&state.db, run, Utc::now()).await?;
                pass.nothing_ready = Some(waiting);
                if let Some(last) = pass.decisions.last_mut() {
                    last.pace.waiting = Some(NOTHING_READY.to_owned());
                    last.pace.waiting_for = Some("nothing_ready");
                }
                if due {
                    stop_locked(state, run, "stuck", false).await?;
                    pass.ended = true;
                    tracing::info!(run = %run.id, "an autopilot run ended: it was stuck on what only the owner moves");
                }
                return Ok(());
            }
        }
        moved(&state.db, run.id, true).await?;
    }
}

/// Why a run with a free slot starts nothing, when nothing it may start is ready.
pub const NOTHING_READY: &str = "nothing it may start is ready";

/// Whether a run still starts and wakes sessions: not stopped, and short of [`DRAIN`] before its end.
pub async fn still_starting(db: &PgPool, run: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from autopilot_runs where id = $1 and stopped_at is null and ends_at - $2 > now())",
    )
    .bind(run)
    .bind(DRAIN)
    .fetch_one(db)
    .await
}

/// The notice a run's session gets [`DRAIN`] before its end: wrap up, with the items it's linked to.
pub fn wrap_up_notice(ends_at: DateTime<Utc>, items: &[(Uuid, String)]) -> String {
    wrap_up_notice_at(Utc::now(), ends_at, items)
}

/// `wrap_up_notice` as it reads at `now`: the evals render it at a fixed time, so its text doesn't change between runs.
pub fn wrap_up_notice_at(
    now: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    items: &[(Uuid, String)],
) -> String {
    let minutes = (ends_at - now).num_minutes().max(0);
    let mut text = format!(
        "sloppod: this session's autopilot run ends at {} UTC, in about {minutes} minutes: wrap up now and start \
         nothing new. If your work is proposed and only waits on review, checks or a merge, there's nothing to wrap \
         up: stop. Otherwise commit and push, then hand the item back with `update_work`, `action: \"wrap_up\"`, its \
         `item` and a `note` of what's done, what's left and what the next session should know. At the end, a \
         running turn is stopped and the session parked.",
        ends_at.format("%H:%M"),
    );
    if !items.is_empty() {
        text.push_str("\n\nThis session is linked to:");
        for (id, title) in items {
            text.push_str(&format!("\n- {title} ({id})"));
        }
    }
    text
}

/// Tells a draining run's sessions that are up to wrap up, once each: those up when it starts draining, and any woken
/// after.
async fn tell_to_wrap_up(state: &AppState, run: &Run) {
    let due: Vec<Uuid> = match sqlx::query_scalar(
        "select s.id from sessions s join autopilot_run_sessions r on r.run_id = s.autopilot_run and r.session_id = s.id \
         where s.autopilot_run = $1 and s.deleted_at is null and s.phase not in ('parked', 'stopped') \
           and r.told_to_wrap_up_at is null",
    )
    .bind(run.id)
    .fetch_all(&state.db)
    .await
    {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!(run = %run.id, error = %e, "listing a run's sessions to tell to wrap up");
            return;
        }
    };
    for id in due {
        let items: Vec<(Uuid, String)> = sqlx::query_as(
            "select i.id, i.title from work_links l join work_items i on i.id = l.item_id \
             where l.kind = 'session' and l.target = $1 and l.status = 'open' order by i.rank",
        )
        .bind(id.to_string())
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        state
            .hub
            .notify(id, wrap_up_notice(run.ends_at, &items))
            .await;
        if let Err(e) = sqlx::query(
            "update autopilot_run_sessions set told_to_wrap_up_at = now() where run_id = $1 and session_id = $2",
        )
        .bind(run.id)
        .bind(id)
        .execute(&state.db)
        .await
        {
            tracing::warn!(session = %id, error = %e, "recording that a session was told to wrap up");
        }
        tracing::info!(session = %id, run = %run.id, "told an autopilot session to wrap up");
    }
}

/// The sessions held after their run ended that are still up, for [`park_held`] to park. Not those news about their own
/// work woke while held (ADR 32's note of 2026-12-10): they're woken as for news, and park again once they've dealt
/// with it, as any session woken for news does.
pub(crate) async fn held_up(db: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select s.id from sessions s join autopilot_runs r on r.id = s.autopilot_run \
         where r.stopped_at is not null and s.deleted_at is null and s.phase not in ('parked', 'stopped') \
         and not exists (select 1 from autopilot_run_sessions rs \
           where rs.run_id = r.id and rs.session_id = s.id and rs.held_wakes > 0)",
    )
    .fetch_all(db)
    .await
}

/// Parks the sessions held after their run ended that are still up ([`held_up`]), stopping a turn first: the run ended
/// at its time or was stopped, and nothing it started spends the account after that. One whose turn hasn't stopped yet
/// is parked at the next pass.
async fn park_held(state: &AppState) {
    let up: Vec<Uuid> = match held_up(&state.db).await {
        Ok(up) => up,
        Err(e) => {
            tracing::warn!(error = %e, "listing held sessions to park");
            return;
        }
    };
    for id in up {
        let Ok(Some(session)) = db::get_session(&state.db, id).await else {
            continue;
        };
        if state.hub.turn_running(id).await {
            state.hub.cancel(id, "the end of its autopilot run").await;
        }
        for _ in 0..10 {
            match lifecycle::park(state, &session, "autopilot_ended").await {
                Ok(()) | Err(crate::session::ParkError::Stopped) => break,
                Err(crate::session::ParkError::InTurn) => {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "parking a session at the end of its run");
                    break;
                }
            }
        }
    }
}

/// Lets go of the sessions held to a run that settled by the lifecycle's own sweep (`park_settled`), which parks one
/// whose work has landed before the controller does: settled, it's done, and no run takes it over.
pub async fn release_settled(db: &PgPool) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "update sessions set autopilot_run = null \
         where autopilot_run is not null and phase = 'parked' and settled_at is not null",
    )
    .execute(db)
    .await?
    .rows_affected())
}

/// Settles the parked sessions of runs whose work has landed (ADR 25): their item's link finishes, which lets the
/// item be done, and a held one is let go.
async fn settle_landed(state: &AppState) {
    if let Err(e) = release_settled(&state.db).await {
        tracing::warn!(error = %e, "letting go of settled autopilot sessions");
    }
    let landed = match db::landed_in_runs(&state.db).await {
        Ok(landed) => landed,
        Err(e) => {
            tracing::warn!(error = %e, "listing autopilot sessions whose work has landed");
            return;
        }
    };
    for session in landed {
        let settled = sqlx::query(
            "update sessions set settled_at = now(), last_settled_at = now(), autopilot_run = null where id = $1 and phase = 'parked'",
        )
        .bind(session.id)
        .execute(&state.db)
        .await;
        if let Err(e) = settled {
            tracing::warn!(session = %session.id, error = %e, "settling an autopilot session");
            continue;
        }
        tracing::info!(session = %session.id, "settled an autopilot session whose work has landed");
        state.hub.broadcast_session(session.id).await;
    }
}

/// Ends a run aimed at `target` once that's settled, saying whether it did. Done, the run's work is all landed, so its
/// sessions are let go; dropped or gone, they wrap up, as when the owner stops a run so, since what they're on may
/// still be wanted.
async fn aim_reached(state: &AppState, run: &Run, target: Uuid) -> anyhow::Result<bool> {
    let item_state: Option<String> =
        sqlx::query_scalar("select state from work_items where id = $1 and graph_id = $2")
            .bind(target)
            .bind(run.graph_id)
            .fetch_optional(&state.db)
            .await?;
    match item_state.as_deref() {
        Some("done") => {
            stop_locked(state, run, "done", true).await?;
            tracing::info!(run = %run.id, %target, "an autopilot run's target is done");
            Ok(true)
        }
        None | Some("dropped") => {
            wind_down_locked(&state.db, run.id, "dropped").await?;
            Ok(true)
        }
        Some(_) => Ok(false),
    }
}

/// Waits for the lock of run `run` and holds it (ADR 38): one pass at a time goes over a run, across replicas, so two
/// can't fill the same free slot, and the owner's stop waits for a pass that's starting or waking sessions. It's held on
/// a connection of its own, so a pass that pauses keeps it, and nobody passes over the run meanwhile.
pub async fn lock_run(locks: &Locks, db: &PgPool, run: Uuid) -> sqlx::Result<Held> {
    locks
        .lock(db, &format!("sloppod.autopilot_run:{run}"))
        .await
}

/// One pass of the controller: ends the runs whose time has come, counts their sessions' slot time, parks idle
/// sessions, tells those of a draining run to wrap up, fills free slots, settles and parks what earlier runs left, and
/// starts the runs' digests that are due. Each run is passed over under its lock, as it is once any pass over it on
/// another replica is done; its measuring and filling at most every [`PASSED_WITHIN`] across replicas ([`take_pass`]).
pub async fn pass(state: &AppState) {
    pass_runs(state, false).await
}

/// [`pass`], prompted by the owner starting or winding down a run: every run is passed over now, however lately
/// another replica passed it.
pub async fn pass_now(state: &AppState) {
    pass_runs(state, true).await
}

async fn pass_runs(state: &AppState, now: bool) {
    settle_landed(state).await;
    let runs = match going(&state.db).await {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!(error = %e, "listing autopilot runs");
            return;
        }
    };
    // Whichever replica passed them, so the gauges this one may export are current, and a run that stopped elsewhere
    // isn't reported.
    if let Err(e) = pace::load(&state.db).await {
        tracing::warn!(error = %e, "reading autopilot runs' paces");
    }
    for run in runs {
        let _run = match lock_run(&LOCKS, &state.db, run.id).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "locking an autopilot run");
                continue;
            }
        };
        let run = match going_run(&state.db, run.id).await {
            Ok(Some(run)) => run,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "reading an autopilot run");
                continue;
            }
        };
        if let Err(e) = pace::count_slots(&state.db, run.id, EVERY).await {
            tracing::warn!(run = %run.id, error = %e, "counting autopilot sessions' slot time");
        }
        pass_over(state, &run, now).await;
    }
    digest::hold_due(state).await;
    park_held(state).await;
    digest::start_due(state).await;
}

/// How lately another replica's measuring and filling a run leaves this one's out: a little less than [`EVERY`], so the
/// replica that did it last usually does it again on its next tick. A minimum interval, not a schedule: a forced pass
/// ([`pass_now`]) can push the next one up to a tick later.
const PASSED_WITHIN: std::time::Duration = std::time::Duration::from_secs(50);

/// Takes run `run`'s measuring and filling, under its lock (ADR 38): unless another replica took it within
/// [`PASSED_WITHIN`] (or `now`), this replica does it, so the run is measured, paced and recorded about once a minute
/// rather than once by each replica.
async fn take_pass(db: &PgPool, run: Uuid, now: bool) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update autopilot_runs set passed_at = now() where id = $1 \
         and ($2 or passed_at is null or passed_at <= now() - make_interval(secs => $3))",
    )
    .bind(run)
    .bind(now)
    .bind(PASSED_WITHIN.as_secs_f64())
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Run `run` as it is now, if it's going.
async fn going_run(db: &PgPool, run: Uuid) -> sqlx::Result<Option<Run>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {RUN_COLUMNS} from autopilot_runs where id = $1 and stopped_at is null"
    )))
    .bind(run)
    .fetch_optional(db)
    .await
}

/// [`pass`] over one run going, under its lock.
async fn pass_over(state: &AppState, run: &Run, now: bool) {
    if let Some(target) = run.target
        && run.stop_requested_at.is_none()
    {
        match aim_reached(state, run, target).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "checking an autopilot run's target")
            }
        }
    }
    if run.ends_at <= Utc::now() {
        if let Err(e) = stop_locked(state, run, "ended", false).await {
            tracing::warn!(run = %run.id, error = %e, "ending an autopilot run");
        }
        return;
    }
    park_idle(state, run).await;
    if run.drains_at() <= Utc::now() {
        tell_to_wrap_up(state, run).await;
    }
    // Ending, wrapping up and parking go on every replica's tick, so none waits on the throttle; measuring and starting
    // sessions, and recording the pace, are done by one replica at a time at most every [`PASSED_WITHIN`].
    match take_pass(&state.db, run.id, now).await {
        Ok(true) => {
            if let Err(e) = fill(state, run).await {
                tracing::warn!(run = %run.id, error = %format!("{e:#}"), "starting sessions for an autopilot run");
            }
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(run = %run.id, error = %e, "taking an autopilot run's pass"),
    }
}

/// Runs the controller every [`EVERY`].
pub async fn run_controller(state: AppState) {
    let mut every = tokio::time::interval(EVERY);
    loop {
        every.tick().await;
        pass(&state).await;
    }
}
