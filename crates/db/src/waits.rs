//! Sessions' waits (#72, ADR 5): what `wait_for` sets, until a time, a GitHub event, a pull request's checks, a check
//! or a deploy ends it.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{AssertSqlSafe, FromRow, PgPool};
use uuid::Uuid;

use sloppod_protocol::api;

use crate::db::{SESSION_COLUMNS, SessionRow, WAITING};
use crate::{notices, replicas};

#[derive(Debug, Clone, FromRow)]
pub struct WaitRow {
    pub id: Uuid,
    pub session_id: Uuid,
    pub reason: String,
    pub until: DateTime<Utc>,
    events: Value,
    pub created_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// How it ended: `time`, `event`, `check`, `check_failed`, `deployed`, `pull`, `stopped`, `ended` or `archived`.
    pub ended_how: Option<String>,
    /// For one an event ended: which of its events fired, and what the delivery was about; for one its check ended,
    /// the run that did.
    pub fired: Option<Value>,
    /// For one that fired: what its session is told, until its queue has taken it (`notified_at`).
    pub notice: Option<String>,
    pub notified_at: Option<DateTime<Utc>>,
    /// For one with a check: how often it runs, in seconds, what it's given, when it runs next, its latest runs (the
    /// latest first) and how many in a row have failed.
    pub check_every_secs: Option<i32>,
    pub check_config: Option<Value>,
    pub check_next_at: Option<DateTime<Utc>>,
    check_runs: Value,
    pub check_failures: i32,
    /// For one that waits for a deploy: the commit the runtime's build has to have in its history.
    pub deployed: Option<String>,
    /// The replica telling its notice, and the number of that claim (ADR 38), which the notice is queued and marked
    /// told under.
    pub claimed_by: Option<Uuid>,
    pub claim: i64,
    /// For one on a pull request's checks: which, and the head commit it follows; and when they're read next.
    pull: Option<Value>,
    pub pull_next_at: Option<DateTime<Utc>>,
    pub pull_read_at: Option<DateTime<Utc>>,
}

impl WaitRow {
    pub fn events(&self) -> Vec<api::WaitEvent> {
        serde_json::from_value(self.events.clone()).unwrap_or_default()
    }

    pub fn check_runs(&self) -> Vec<api::WaitCheckRun> {
        serde_json::from_value(self.check_runs.clone()).unwrap_or_default()
    }

    pub fn pull(&self) -> Option<api::WaitPull> {
        self.pull
            .clone()
            .and_then(|pull| serde_json::from_value(pull).ok())
    }

    pub fn to_api(&self) -> api::Wait {
        api::Wait {
            id: self.id,
            reason: self.reason.clone(),
            until: self.until.to_rfc3339(),
            events: self.events(),
            created_at: self.created_at.to_rfc3339(),
            ended_at: self.ended_at.map(|at| at.to_rfc3339()),
            ended: self.ended_how.clone(),
            deployed: self.deployed.clone(),
            check: self.check_every_secs.map(|every| api::WaitCheck {
                every_secs: every.max(0) as u32,
                config: self.check_config.clone().unwrap_or(Value::Null),
                next_at: self
                    .check_next_at
                    .filter(|_| self.ended_at.is_none())
                    .map(|at| at.to_rfc3339()),
                failures: self.check_failures.max(0) as u32,
                runs: self.check_runs(),
            }),
            pull: self.pull(),
        }
    }
}

const COLUMNS: &str = "id, session_id, reason, until, events, created_at, ended_at, ended_how, fired, notice, notified_at, \
     check_every_secs, check_config, check_next_at, check_runs, check_failures, deployed, claimed_by, claim, pull, \
     pull_next_at, pull_read_at";

/// A check a wait is set with: its module, how often it runs, what it's given, and its first run, which `wait_for`
/// made as it set the wait.
pub struct NewCheck<'a> {
    pub module: &'a [u8],
    pub every_secs: i32,
    pub config: &'a Value,
    pub next_at: DateTime<Utc>,
    pub first_run: &'a api::WaitCheckRun,
}

pub async fn insert(
    db: &PgPool,
    session: Uuid,
    reason: &str,
    until: DateTime<Utc>,
    events: &[api::WaitEvent],
    check: Option<&NewCheck<'_>>,
    deployed: Option<&str>,
) -> sqlx::Result<WaitRow> {
    insert_with(db, session, reason, until, events, check, deployed, None).await
}

/// A wait's pull request, and when its checks are read next.
pub struct NewPull<'a> {
    pub pull: &'a api::WaitPull,
    pub next_at: DateTime<Utc>,
    /// When the read it was set from started.
    pub read_at: DateTime<Utc>,
}

/// [`insert`], with a pull request whose checks also end the wait.
#[allow(clippy::too_many_arguments)]
pub async fn insert_with(
    db: &PgPool,
    session: Uuid,
    reason: &str,
    until: DateTime<Utc>,
    events: &[api::WaitEvent],
    check: Option<&NewCheck<'_>>,
    deployed: Option<&str>,
    pull: Option<&NewPull<'_>>,
) -> sqlx::Result<WaitRow> {
    let events = serde_json::to_value(events).expect("wait events serialize");
    let mut tx = db.begin().await?;
    let wait: WaitRow = sqlx::query_as(AssertSqlSafe(format!(
        "insert into session_waits (id, session_id, reason, until, events, check_every_secs, check_config, \
           check_next_at, check_runs, check_failures, deployed, pull, pull_next_at, pull_read_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, coalesce($9, '[]'::jsonb), $10, $11, $12, $13, $14) returning {COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(session)
    .bind(reason)
    .bind(until)
    .bind(events)
    .bind(check.map(|c| c.every_secs))
    .bind(check.map(|c| c.config))
    .bind(check.map(|c| c.next_at))
    .bind(check.map(|c| Value::Array(vec![serde_json::to_value(c.first_run).expect("a run serializes")])))
    .bind(check.map_or(0, |c| i32::from(c.first_run.error.is_some())))
    .bind(deployed)
    .bind(pull.map(|p| serde_json::to_value(p.pull).expect("a pull request serializes")))
    .bind(pull.map(|p| p.next_at))
    .bind(pull.map(|p| p.read_at))
    .fetch_one(&mut *tx)
    .await?;
    if let Some(check) = check {
        sqlx::query("insert into session_wait_modules (wait_id, module) values ($1, $2)")
            .bind(wait.id)
            .bind(check.module)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(wait)
}

/// The module of wait `id`'s check.
pub async fn module(db: &PgPool, id: Uuid) -> sqlx::Result<Option<Vec<u8>>> {
    sqlx::query_scalar("select module from session_wait_modules where wait_id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
}

/// How many of a check's runs a wait keeps.
const RUNS_KEPT: i64 = 10;

/// Takes the open waits whose check is due by `now`, at most `limit` of them, setting each one's next run `every`
/// later and up to a tenth of that more, so runs set together spread out; not those of deleted sessions. Another
/// runtime taking them at once takes others.
pub async fn take_due_checks(
    db: &PgPool,
    now: DateTime<Utc>,
    limit: i64,
) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set check_next_at = $1 + make_interval(secs => check_every_secs * (1 + random() / 10)) \
         where id in (select id from session_waits w where ended_at is null and check_next_at <= $1 \
           and exists (select 1 from sessions s where s.id = w.session_id and s.deleted_at is null) \
           order by check_next_at limit $2 for update skip locked) \
         returning {COLUMNS}"
    )))
    .bind(now)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Keeps a run of open wait `id`'s check, the latest first, and counts the runs that failed in a row; `None` once the
/// wait has ended.
pub async fn record_check(
    db: &PgPool,
    id: Uuid,
    run: &api::WaitCheckRun,
) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set \
           check_runs = (select coalesce(jsonb_agg(r order by i), '[]'::jsonb) \
             from jsonb_array_elements(jsonb_build_array($2::jsonb) || check_runs) with ordinality as t(r, i) \
             where i <= $3), \
           check_failures = case when $4 then check_failures + 1 else 0 end \
         where id = $1 and ended_at is null returning {COLUMNS}"
    )))
    .bind(id)
    .bind(serde_json::to_value(run).expect("a run serializes"))
    .bind(RUNS_KEPT)
    .bind(run.error.is_some())
    .fetch_optional(db)
    .await
}

/// Takes the open waits on a pull request's checks that are due to be read by `now`, at most `limit` of them, setting
/// each one's next read `every` later; not those of deleted sessions. Another runtime taking them at once takes others.
pub async fn take_due_pulls(
    db: &PgPool,
    now: DateTime<Utc>,
    every: chrono::Duration,
    limit: i64,
) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set pull_next_at = $1 + make_interval(secs => $2) \
         where id in (select id from session_waits w where ended_at is null and pull_next_at <= $1 \
           and exists (select 1 from sessions s where s.id = w.session_id and s.deleted_at is null) \
           order by pull_next_at limit $3 for update skip locked) \
         returning {COLUMNS}"
    )))
    .bind(now)
    .bind(every.num_seconds() as f64)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// The open waits on the checks of a pull request of `repo`, of sessions owned by one of `owners`: what a delivery
/// about the repository's checks from those owners' GitHub Apps has their checks read again for.
pub async fn on_pulls(db: &PgPool, owners: &[String], repo: &str) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {} from session_waits w join sessions s on s.id = w.session_id \
         where w.ended_at is null and w.pull is not null and s.owner = any($1) and s.deleted_at is null \
           and lower(w.pull->>'repo') = lower($2) \
         order by w.created_at",
        COLUMNS
            .split(", ")
            .map(|c| format!("w.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    )))
    .bind(owners)
    .bind(repo)
    .fetch_all(db)
    .await
}

/// Applies a read of open wait `id`'s pull request that started at `read_at`: what it now follows (`pull`), and, if
/// given, when its checks are read next; only if the read it was worked out from, `from`, is still the latest applied
/// and started no later. `None` otherwise ([`get_open`] says which), or once the wait has ended.
pub async fn observe_pull(
    db: &PgPool,
    id: Uuid,
    read_at: DateTime<Utc>,
    from: Option<DateTime<Utc>>,
    pull: &api::WaitPull,
    next_at: Option<DateTime<Utc>>,
) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set pull = $3, pull_read_at = $2, pull_next_at = coalesce($4, pull_next_at) \
         where id = $1 and ended_at is null and pull is not null and pull_read_at is not distinct from $5 \
           and ($5::timestamptz is null or $5 <= $2) \
         returning {COLUMNS}"
    )))
    .bind(id)
    .bind(read_at)
    .bind(serde_json::to_value(pull).expect("a pull request serializes"))
    .bind(next_at)
    .bind(from)
    .fetch_optional(db)
    .await
}

/// Open wait `id`, as it is now.
pub async fn get_open(db: &PgPool, id: Uuid) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from session_waits where id = $1 and ended_at is null"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Ends open wait `id` on its pull request's checks, as [`end`] does, if the read that started at `read_at` is still
/// the latest applied to it.
pub async fn end_pull(
    db: &PgPool,
    id: Uuid,
    read_at: DateTime<Utc>,
    fired: &Value,
    notice: &str,
) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set ended_at = now(), ended_how = 'pull', fired = $3, notice = $4 \
         where id = $1 and ended_at is null and pull_read_at = $2 returning {COLUMNS}"
    )))
    .bind(id)
    .bind(read_at)
    .bind(fired)
    .bind(notice)
    .fetch_optional(db)
    .await
}

/// The database's clock, which reads of waiting pull requests are ordered by, so replicas' clocks needn't agree.
pub async fn clock(db: &PgPool) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("select now()").fetch_one(db).await
}

/// The session's open waits, the soonest timer first.
pub async fn open(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from session_waits where session_id = $1 and ended_at is null order by until, created_at"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// Ends the session's open wait `id`, saying how, and what fired it for one an event ended. One that fired keeps its
/// `notice` with the ending, for [`told`] to mark once the session's queue has it, so a restart in between doesn't lose
/// it ([`untold`]). `None` when it isn't one of the session's open waits: another ending got there first, or there's
/// no such wait.
pub async fn end(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    how: &str,
    fired: Option<&Value>,
    notice: Option<&str>,
) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set ended_at = now(), ended_how = $3, fired = $4, notice = $5 \
         where id = $1 and session_id = $2 and ended_at is null returning {COLUMNS}"
    )))
    .bind(id)
    .bind(session)
    .bind(how)
    .bind(fired)
    .bind(notice)
    .fetch_optional(db)
    .await
}

/// Ends all of the session's open waits, saying how; returns those it ended.
pub async fn end_all(db: &PgPool, session: Uuid, how: &str) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set ended_at = now(), ended_how = $2 \
         where session_id = $1 and ended_at is null returning {COLUMNS}"
    )))
    .bind(session)
    .bind(how)
    .fetch_all(db)
    .await
}

/// The open waits for a deploy, with their sessions' owners, the oldest first; not those of deleted sessions.
pub async fn open_deployed(db: &PgPool) -> sqlx::Result<Vec<(WaitRow, String)>> {
    let rows: Vec<WaitWithOwner> = sqlx::query_as(AssertSqlSafe(format!(
        "select {}, s.owner from session_waits w join sessions s on s.id = w.session_id \
         where w.ended_at is null and w.deployed is not null and s.deleted_at is null \
         order by w.created_at",
        prefixed("w")
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|r| (r.wait, r.owner)).collect())
}

#[derive(FromRow)]
struct WaitWithOwner {
    #[sqlx(flatten)]
    wait: WaitRow,
    owner: String,
}

/// [`COLUMNS`], each of the table `alias`.
fn prefixed(alias: &str) -> String {
    COLUMNS
        .split(", ")
        .map(|c| format!("{alias}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The open waits whose timer has run out by `now`.
pub async fn due(db: &PgPool, now: DateTime<Utc>) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {COLUMNS} from session_waits where ended_at is null and until <= $1 order by until"
    )))
    .bind(now)
    .fetch_all(db)
    .await
}

/// The open waits of sessions owned by one of `owners` that listen for `event` on `repo`, with their sessions'
/// owners: what a delivery from those owners' GitHub Apps may end.
pub async fn listening(
    db: &PgPool,
    owners: &[String],
    event: &str,
    repo: &str,
) -> sqlx::Result<Vec<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {} from session_waits w join sessions s on s.id = w.session_id \
         where w.ended_at is null and s.owner = any($1) \
           and exists (select 1 from jsonb_array_elements(w.events) e \
             where e->>'event' = $2 and lower(e->>'repo') = lower($3)) \
         order by w.created_at",
        prefixed("w")
    )))
    .bind(owners)
    .bind(event)
    .bind(repo)
    .fetch_all(db)
    .await
}

/// Claims wait `id`'s notice for `replica` to tell (ADR 38), if it fired and its session hasn't been told: unclaimed,
/// claimed by a replica that died since, or by `replica` itself, which is trying again. The row comes back with the
/// claim's number, which the notice is queued and marked told under. A draining replica still claims the notice of a
/// wait it ended: the loops that end waits stop ending them as it drains, and finish telling those they ended.
pub async fn claim_notice(db: &PgPool, id: Uuid, replica: Uuid) -> sqlx::Result<Option<WaitRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set claimed_by = $2, claim = claim + 1 \
         where id = $1 and notice is not null and notified_at is null and (claimed_by = $2 or {}) \
         returning {COLUMNS}",
        replicas::lapsed("claimed_by", "$3")
    )))
    .bind(id)
    .bind(replica)
    .bind(replicas::DEAD_AFTER.as_secs_f64())
    .fetch_optional(db)
    .await
}

/// Claims, for `replica`, the waits that fired before `ended_before` whose notice their session's queue hasn't taken
/// yet (a restart came in between, or keeping the queue failed), as [`claim_notice`] does: not those another live
/// replica holds. Another replica claiming at once claims others.
pub async fn claim_untold(
    db: &PgPool,
    ended_before: DateTime<Utc>,
    replica: Uuid,
) -> sqlx::Result<Vec<WaitRow>> {
    if crate::claims::stopping(replica) {
        return Ok(Vec::new());
    }
    sqlx::query_as(AssertSqlSafe(format!(
        "update session_waits set claimed_by = $2, claim = claim + 1 \
         where id in (select id from session_waits \
           where notice is not null and notified_at is null and ended_at <= $1 and (claimed_by = $2 or {}) \
           order by ended_at for update skip locked) \
         returning {COLUMNS}",
        replicas::lapsed("claimed_by", "$3")
    )))
    .bind(ended_before)
    .bind(replica)
    .bind(replicas::DEAD_AFTER.as_secs_f64())
    .fetch_all(db)
    .await
}

/// Notes that the session's queue has taken the notice of wait `id`, which fired, under `claim`, and counts the wake it
/// asked for; its receipt goes, since nothing can queue the notice once it's marked told. Says whether this was the
/// first to note it: not if it was already, or if a newer claim was taken on it meanwhile, whose teller notes it.
pub async fn told(db: &PgPool, id: Uuid, claim: i64) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    let session: Option<Uuid> = sqlx::query_scalar(
        "update session_waits set notified_at = now() \
         where id = $1 and claim = $2 and notice is not null and notified_at is null returning session_id",
    )
    .bind(id)
    .bind(claim)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(session) = session else {
        return Ok(false);
    };
    sqlx::query("update sessions set condition_wakes = condition_wakes + 1 where id = $1")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from notice_receipts where session_id = $1 and notice_id = $2")
        .bind(session)
        .bind(notices::wait_notice(id))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Notes whether the session parks once it's quiet while it has open waits.
pub async fn set_parks(db: &PgPool, session: Uuid, parks: bool) -> sqlx::Result<()> {
    sqlx::query("update sessions set parks_for_waits = $2 where id = $1 and parks_for_waits <> $2")
        .bind(session)
        .bind(parks)
        .execute(db)
        .await
        .map(|_| ())
}

/// The work sessions, sub-sessions included, to park for their open waits: idle and quiet since `quiet_since`, not
/// deleted, and not kept up by the user waking them or writing to them since. Whether something of the agent's keeps
/// one up is the hub's to say as it parks it.
pub async fn to_park(db: &PgPool, quiet_since: DateTime<Utc>) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where parks_for_waits and kind = 'work' and phase = 'idle' \
           and deleted_at is null and active_at <= $1 and {WAITING}"
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(crate::db::readable_rows)
}
