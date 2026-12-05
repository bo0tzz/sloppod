//! Pacing a run by its account's five-hour windows (ADR 32, step 3). A run on an account with usage limits reads how
//! fast its sessions spend back from the quota gauges the runtime exports (`crate::metrics`), through the deployment's
//! Prometheus-compatible query API (`telemetry.metricsQuery`), and starts sessions only as fast as the window has room
//! for. A run on an endpoint has no windows: it fills its slots.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::Run;
use crate::AppState;
use crate::credentials::ENDPOINT;

/// How long a five-hour window lasts.
pub const WINDOW: Duration = Duration::hours(5);

/// How far back the rate is measured.
const MEASURED_OVER: Duration = Duration::minutes(20);

/// The least span of readings a rate is measured over: less is too noisy to pace by.
const LEAST_MEASURED: Duration = Duration::minutes(10);

/// How long a run waits after adding a session before adding another.
const ADD_EVERY: Duration = Duration::minutes(10);

/// How many sessions a run has going at most while it has no rate yet.
const UNMEASURED_MOST: i64 = 2;

/// The window boundaries offered as ends, at most.
const BOUNDARIES_OFFERED: usize = 12;

/// The windows an account's run can end at, for the owner's end picker. `None` for an endpoint, which has none.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Windows {
    /// When each window from now resets, the first of them the one running now if there is one.
    pub boundaries: Vec<DateTime<Utc>>,
    /// When the account's weekly window resets, if it's known: the windows after it spend the next week's.
    pub weekly_reset: Option<DateTime<Utc>>,
    /// Whether the deployment has a query API to pace by; a run can't start without one.
    pub metrics_query: bool,
}

/// The boundaries of the five-hour windows from `now` to `until`: the running window's reset and every five hours
/// after it, or every five hours from now when none is running, since autopilot starts the next one at once.
pub fn boundaries(
    now: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
    until: DateTime<Utc>,
) -> Vec<DateTime<Utc>> {
    let first = match resets_at {
        Some(at) if at > now => at,
        _ => now + WINDOW,
    };
    std::iter::successors(Some(first), |at| Some(*at + WINDOW))
        .take_while(|at| *at <= until)
        .collect()
}

/// How far past a boundary an end still picks it: one offered while no window was running moves on with the clock.
const SNAP_SLACK: Duration = Duration::minutes(5);

/// Where a run picked to end at `ends_at` ends: at the last of the [`boundaries`] at or before it (or within
/// [`SNAP_SLACK`] after it), or at `ends_at` itself when it comes before the first one. Worked out rather than listed, so
/// an end however far off costs nothing.
pub fn snap(
    now: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
    ends_at: DateTime<Utc>,
) -> DateTime<Utc> {
    let first = match resets_at {
        Some(at) if at > now => at,
        _ => now + WINDOW,
    };
    let Some(latest) = ends_at.checked_add_signed(SNAP_SLACK) else {
        return ends_at;
    };
    if latest < first {
        return ends_at;
    }
    let windows = (latest - first).num_seconds() / WINDOW.num_seconds();
    first + Duration::seconds(windows * WINDOW.num_seconds())
}

/// Whether runs on an account are paced: it has windows, unlike an endpoint.
pub fn metered(kind: &str) -> bool {
    kind != ENDPOINT
}

/// The deployment's query API, unless it has none.
pub fn query_url(state: &AppState) -> Option<&str> {
    state
        .config
        .metrics_query
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
}

/// A window of an account's quota as it stands now: how much is used and when it resets.
pub(super) fn window(
    quota: Option<&sloppod_protocol::api::Quota>,
    name: &str,
) -> (f64, Option<DateTime<Utc>>) {
    let Some(window) = quota.and_then(|q| q.windows.iter().find(|w| w.window == name)) else {
        return (0.0, None);
    };
    let resets_at = window
        .resets_at
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    (window.utilization.unwrap_or(0.0), resets_at)
}

/// An account's windows from now, for the end picker; `None` for an endpoint, or an account that isn't the owner's.
pub async fn windows(
    state: &AppState,
    owner: &str,
    account: Uuid,
) -> anyhow::Result<Option<Windows>> {
    let Some(row) = state
        .credentials
        .list(owner)
        .await?
        .into_iter()
        .find(|c| c.id == account)
    else {
        return Ok(None);
    };
    if !metered(&row.kind) {
        return Ok(None);
    }
    let now = Utc::now();
    let quota = crate::quota::for_credential(&state.db, account, now).await?;
    let (_, resets_at) = window(quota.as_ref(), "five_hour");
    let (_, weekly_reset) = window(quota.as_ref(), "seven_day");
    Ok(Some(Windows {
        boundaries: offered(now, resets_at),
        weekly_reset,
        metrics_query: query_url(state).is_some(),
    }))
}

/// The [`boundaries`] offered as ends: those more than [`super::SOONEST`] away, which a run can still end at.
fn offered(now: DateTime<Utc>, resets_at: Option<DateTime<Utc>>) -> Vec<DateTime<Utc>> {
    boundaries(now, resets_at, now + super::LONGEST)
        .into_iter()
        .filter(|at| *at > now + super::SOONEST)
        .take(BOUNDARIES_OFFERED)
        .collect()
}

/// When an account's running five-hour window resets, which its windows' boundaries go by.
pub async fn five_hour_reset(
    db: &PgPool,
    account: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    let quota = crate::quota::for_credential(db, account, now).await?;
    Ok(window(quota.as_ref(), "five_hour").1)
}

/// The last of the [`boundaries`] at or before `cap`, with none of [`snap`]'s slack past it: where a run aimed at an
/// item ends, a cap rather than a time the owner picked.
pub fn latest_end(
    now: DateTime<Utc>,
    resets_at: Option<DateTime<Utc>>,
    cap: DateTime<Utc>,
) -> DateTime<Utc> {
    snap(now, resets_at, cap - SNAP_SLACK)
}

/// One reading of a gauge: seconds since the epoch, and its value.
pub type Reading = (f64, f64);

/// How much a window's utilization rose over `readings`: every step up, so a window that resets in between doesn't
/// count against it.
pub fn rise(readings: &[Reading]) -> f64 {
    readings
        .windows(2)
        .map(|pair| (pair[1].1 - pair[0].1).max(0.0))
        .sum()
}

/// How fast one session in a turn spends the five-hour window, in utilization per hour, from the window's utilization
/// and the number of sessions in a turn on the account over the same time. The rise is every step up, so a window
/// that resets in between doesn't count against it. `None` without enough to measure it by: readings over less than
/// [`LEAST_MEASURED`], no session in a turn, or no rise.
pub fn rate(utilization: &[Reading], in_turn: &[Reading]) -> Option<f64> {
    let (first, last) = (utilization.first()?, utilization.last()?);
    let hours = (last.0 - first.0) / 3600.0;
    if hours * 3600.0 < LEAST_MEASURED.num_seconds() as f64 {
        return None;
    }
    let rise = rise(utilization);
    let counted: Vec<f64> = in_turn
        .iter()
        .filter(|(at, _)| *at >= first.0 && *at <= last.0)
        .map(|(_, n)| *n)
        .collect();
    if counted.is_empty() {
        return None;
    }
    let in_turn = counted.iter().sum::<f64>() / counted.len() as f64;
    (rise > 0.0 && in_turn > 0.0).then(|| rise / in_turn / hours)
}

/// What the controller knows of a run's account at a pass, to pace it by.
#[derive(Debug, Clone, PartialEq)]
pub struct Measure {
    pub now: DateTime<Utc>,
    /// How much of the five-hour window is used, 0 to 1.
    pub used: f64,
    /// When the window running now resets; `None` when none is.
    pub resets_at: Option<DateTime<Utc>>,
    /// Whether the account's provider refuses it now.
    pub limited: bool,
    /// Utilization per hour per session in a turn, once measured.
    pub rate: Option<f64>,
    /// How long the run's finished sessions were in a turn on average (earlier runs' when it has none yet).
    pub turn_time: Option<Duration>,
}

impl Measure {
    /// When the window the run is in ends: the running one's reset, or five hours from now, as starting a session
    /// starts one.
    fn window_end(&self) -> DateTime<Utc> {
        match self.resets_at {
            Some(at) if at > self.now => at,
            _ => self.now + WINDOW,
        }
    }

    /// What's left of the window.
    fn left(&self) -> f64 {
        match self.resets_at {
            Some(at) if at > self.now => (1.0 - self.used).max(0.0),
            _ => 1.0,
        }
    }
}

/// How the run is pacing, as last decided, for the owner to see on the run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pace {
    pub at: DateTime<Utc>,
    /// Utilization per hour per session in a turn, once measured.
    pub rate: Option<f64>,
    /// How many sessions the window has room for, capped by the slots, once there's a rate.
    pub target: Option<i64>,
    /// Whether the window running now is the run's last.
    pub last_window: bool,
    /// Why it starts nothing now, when it doesn't.
    pub waiting: Option<String>,
    /// Whether the run is done: in its last window, with no session holding a slot and too little left of the window
    /// to see one through. Left going, it would start one anyway once its rate, with nothing in a turn, goes unmeasured.
    #[serde(skip)]
    pub spent: bool,
}

/// Whether a run may add a session now, with `taken` of its `slots` taken and the last one added at `last_added`,
/// paced by `measure` until `ends_at`.
pub fn decide(
    measure: &Measure,
    slots: i64,
    taken: i64,
    last_added: Option<DateTime<Utc>>,
    ends_at: DateTime<Utc>,
) -> Pace {
    let now = measure.now;
    let window_end = measure.window_end();
    let left = measure.left();
    let target = measure.rate.map(|rate| {
        let hours = (window_end - now).num_seconds().max(60) as f64 / 3600.0;
        ((left / hours / rate).round() as i64).clamp(0, slots)
    });
    let last_window = ends_at <= window_end;
    let short = match (last_window, measure.rate, measure.turn_time) {
        (true, Some(rate), Some(turn)) => {
            left < (taken + 1) as f64 * rate * turn.num_seconds() as f64 / 3600.0
        }
        _ => false,
    };
    let waiting = if taken >= slots {
        Some("every slot is taken".to_owned())
    } else if measure.limited {
        Some("the account is at its usage limit".to_owned())
    } else if taken > 0
        && let Some(at) = last_added
        && now < at + ADD_EVERY
    {
        Some(format!(
            "it adds a session at most every {} minutes",
            ADD_EVERY.num_minutes()
        ))
    } else if measure.rate.is_none() && taken >= UNMEASURED_MOST {
        Some(format!(
            "without a measured rate it runs at most {UNMEASURED_MOST} sessions"
        ))
    } else if let Some(target) = target
        && taken >= target
    {
        Some(format!("the window has room for {target} sessions"))
    } else if short {
        Some("what's left of its last window wouldn't see another session through".to_owned())
    } else {
        None
    };
    Pace {
        at: now,
        rate: measure.rate,
        target,
        last_window,
        waiting,
        spent: short && taken == 0,
    }
}

/// The last pace of each run going, by run.
static PACES: LazyLock<Mutex<HashMap<Uuid, Pace>>> = LazyLock::new(Default::default);

/// A run's last pace, if it's paced.
pub fn last(run: Uuid) -> Option<Pace> {
    PACES.lock().unwrap().get(&run).cloned()
}

pub fn record(run: Uuid, pace: Pace) {
    PACES.lock().unwrap().insert(run, pace);
}

pub fn forget(run: Uuid) {
    PACES.lock().unwrap().remove(&run);
}

/// The utilization gauge's name under either spelling.
const UTILIZATION: &str = "sloppod[._]quota[._]utilization(_ratio)?";

/// The gauge of sessions in a turn on an account, under either spelling.
const IN_TURN: &str = "sloppod[._]quota[._]sessions[._]in[._]turn";

/// The most readings of a series a range query asks for.
const MOST_READINGS: i64 = 1000;

/// A Prometheus-compatible query API (`/api/v1/query_range`).
pub struct Query<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
}

pub(super) static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("building the metrics query client")
});

/// A label of a series under either spelling: as the runtime exports it (`sloppod.credential.id`), or as a store
/// that converts names to Prometheus' has it (`sloppod_credential_id`).
fn label<'a>(metric: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a str> {
    metric
        .get(name)
        .or_else(|| metric.get(&name.replace('.', "_")))
        .and_then(Value::as_str)
}

impl Query<'_> {
    /// A gauge's readings for an account from `start` to `end`, a minute apart or more, for one window of it if `window`
    /// says which. `name` is a regex of the gauge's name under either spelling. Series that differ in other labels
    /// are merged, keeping the highest reading at each time.
    async fn readings(
        &self,
        name: &str,
        account: Uuid,
        window: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<Vec<Reading>> {
        // Further apart over a long span, so it stays within what a store answers for one series.
        let step = ((end - start).num_seconds() / MOST_READINGS).max(60);
        let url = reqwest::Url::parse_with_params(
            &format!("{}/api/v1/query_range", self.base.trim_end_matches('/')),
            &[
                ("query", format!("{{__name__=~\"{name}\"}}")),
                ("start", start.timestamp().to_string()),
                ("end", end.timestamp().to_string()),
                ("step", step.to_string()),
            ],
        )?;
        let body: Value = self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if body["status"] != "success" {
            anyhow::bail!("the query failed: {}", body["error"]);
        }
        let account = account.to_string();
        let mut merged: BTreeMap<i64, f64> = BTreeMap::new();
        for series in body["data"]["result"].as_array().into_iter().flatten() {
            let Some(metric) = series["metric"].as_object() else {
                continue;
            };
            if label(metric, "sloppod.credential.id") != Some(account.as_str())
                || window.is_some_and(|w| label(metric, "sloppod.quota.window") != Some(w))
            {
                continue;
            }
            for point in series["values"].as_array().into_iter().flatten() {
                let at = point[0].as_f64();
                let value = point[1].as_str().and_then(|v| v.parse::<f64>().ok());
                if let (Some(at), Some(value)) = (at, value) {
                    let kept = merged.entry(at as i64).or_insert(value);
                    *kept = kept.max(value);
                }
            }
        }
        Ok(merged
            .into_iter()
            .map(|(at, value)| (at as f64, value))
            .collect())
    }

    /// An account's five-hour and weekly utilization, and its sessions in a turn, from `start` to `end`.
    pub async fn usage(
        &self,
        account: Uuid,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> anyhow::Result<(Vec<Reading>, Vec<Reading>, Vec<Reading>)> {
        let five_hour = self
            .readings(UTILIZATION, account, Some("five_hour"), start, end)
            .await?;
        let seven_day = self
            .readings(UTILIZATION, account, Some("seven_day"), start, end)
            .await?;
        let in_turn = self.readings(IN_TURN, account, None, start, end).await?;
        Ok((five_hour, seven_day, in_turn))
    }

    /// An account's rate per session in a turn over the last [`MEASURED_OVER`] before `now`.
    pub async fn rate(&self, account: Uuid, now: DateTime<Utc>) -> anyhow::Result<Option<f64>> {
        let start = now - MEASURED_OVER;
        let utilization = self
            .readings(UTILIZATION, account, Some("five_hour"), start, now)
            .await?;
        let in_turn = self.readings(IN_TURN, account, None, start, now).await?;
        Ok(rate(&utilization, &in_turn))
    }
}

/// How long sessions autopilot started were in a turn on average, among those that finished, their work landed: the
/// run's own, or the owner's earlier runs' when it has none yet.
pub(super) async fn turn_time(db: &PgPool, run: &Run) -> sqlx::Result<Option<Duration>> {
    let average = async |only_this_run: bool| -> sqlx::Result<Option<f64>> {
        sqlx::query_scalar(
            "select avg(t)::float8 from ( \
               select sum(r.turn_seconds) as t from autopilot_run_sessions r \
               join sessions s on s.id = r.session_id join autopilot_runs a on a.id = r.run_id \
               where s.settled_at is not null and a.owner = $1 \
                 and (not $3 or r.session_id in (select session_id from autopilot_run_sessions where run_id = $2)) \
               group by r.session_id) finished",
        )
        .bind(&run.owner)
        .bind(run.id)
        .bind(only_this_run)
        .fetch_one(db)
        .await
    };
    let seconds = match average(true).await? {
        Some(seconds) => Some(seconds),
        None => average(false).await?,
    };
    Ok(seconds.map(|s| Duration::seconds(s as i64)))
}

/// What the controller paces a run by at this pass: `Ok(None)` for a run that isn't paced, on an endpoint; `Err` says
/// why it can't be measured, and the run starts nothing new until it can.
pub async fn measure(
    state: &AppState,
    run: &Run,
) -> anyhow::Result<Result<Option<Measure>, String>> {
    let kind: Option<String> = sqlx::query_scalar("select kind from credentials where id = $1")
        .bind(run.account)
        .fetch_optional(&state.db)
        .await?;
    if !kind.as_deref().is_some_and(metered) {
        return Ok(Ok(None));
    }
    let Some(base) = query_url(state) else {
        return Ok(Err("the deployment has no metrics query API".into()));
    };
    let now = Utc::now();
    let quota = crate::quota::for_credential(&state.db, run.account, now).await?;
    let (used, resets_at) = window(quota.as_ref(), "five_hour");
    let rate = match (Query { http: &HTTP, base }).rate(run.account, now).await {
        Ok(rate) => rate,
        Err(e) => return Ok(Err(format!("reading the metrics: {e:#}"))),
    };
    Ok(Ok(Some(Measure {
        now,
        used,
        resets_at,
        limited: quota.is_some_and(|q| q.limited),
        rate,
        turn_time: turn_time(&state.db, run).await?,
    })))
}

/// When a run last added a session, started or woken.
pub async fn last_added(db: &PgPool, run: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar("select max(added_at) from autopilot_run_sessions where run_id = $1")
        .bind(run)
        .fetch_one(db)
        .await
}

/// Counts a controller's tick, `every`, towards the turn time of each run's sessions in a turn now: sampled as the
/// rate's sessions in a turn are, a minute at a time.
pub async fn count_turns(db: &PgPool, every: std::time::Duration) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_run_sessions r set turn_seconds = r.turn_seconds + $1 \
         from sessions s join autopilot_runs a on a.id = s.autopilot_run \
         where s.id = r.session_id and r.run_id = s.autopilot_run and a.stopped_at is null \
           and s.phase = 'working' and s.deleted_at is null",
    )
    .bind(every.as_secs() as i32)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::extract::Query as Params;
    use axum::routing::get;
    use serde_json::json;

    use super::*;

    pub(crate) fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
    }

    #[test]
    fn the_boundaries_are_the_running_windows_reset_and_every_five_hours_after() {
        let now = at(0);
        assert_eq!(
            boundaries(now, Some(at(40)), at(40 + 600)),
            [at(40), at(340), at(640)]
        );
        // None running, or one that has reset: the next starts now.
        assert_eq!(boundaries(now, None, at(600)), [at(300), at(600)]);
        assert_eq!(boundaries(now, Some(at(-5)), at(599)), [at(300)]);
    }

    #[test]
    fn a_reset_too_soon_to_wrap_up_by_is_not_offered() {
        // The running window resets in 21 minutes: a run ending then would drain from a minute in.
        let offered = |resets_at| offered(at(0), Some(resets_at));
        assert_eq!(offered(at(21))[0], at(321));
        assert_eq!(offered(at(21)).len(), BOUNDARIES_OFFERED);
        assert_eq!(offered(at(22))[0], at(22));
    }

    #[test]
    fn an_aimed_run_ends_at_the_last_boundary_within_its_cap() {
        // A week from now, with the running window resetting 3h02m from now: the boundary 2 minutes past the week, which
        // an end the owner picked would snap to, is past the cap.
        let cap = at(7 * 24 * 60);
        assert_eq!(snap(at(0), Some(at(182)), cap), cap + Duration::minutes(2));
        assert_eq!(
            latest_end(at(0), Some(at(182)), cap),
            cap - Duration::minutes(298)
        );
        // One on the cap is kept.
        assert_eq!(latest_end(at(0), Some(at(180)), cap), cap);
    }

    #[test]
    fn an_end_between_boundaries_stops_at_the_one_before_it() {
        let snap = |ends_at| snap(at(0), Some(at(40)), ends_at);
        assert_eq!(snap(at(500)), at(340));
        assert_eq!(snap(at(340)), at(340));
        assert_eq!(snap(at(900)), at(640));
        // Before the first: as picked.
        assert_eq!(snap(at(20)), at(20));
        // A boundary offered a little earlier, while no window was running, still picks the one it was.
        assert_eq!(snap(at(337)), at(340));
        assert_eq!(snap(at(334)), at(40));
        // With no window running, from five hours from now.
        assert_eq!(super::snap(at(0), None, at(650)), at(600));
        assert_eq!(super::snap(at(0), Some(at(-5)), at(290)), at(290));
        // However far off, it's worked out, not listed.
        let far = DateTime::<Utc>::MAX_UTC;
        assert_eq!(super::snap(at(0), None, far), far);
        let year_9999 = DateTime::parse_from_rfc3339("9999-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        assert!(super::snap(at(0), None, year_9999) <= year_9999);
    }

    fn minutes(values: &[(i64, f64)]) -> Vec<Reading> {
        values
            .iter()
            .map(|(m, v)| (at(*m).timestamp() as f64, *v))
            .collect()
    }

    #[test]
    fn the_rate_is_the_rise_over_the_sessions_in_a_turn() {
        // 6% over 20 minutes with two sessions in a turn: 9% an hour each.
        let utilization = minutes(&[(0, 0.10), (10, 0.13), (20, 0.16)]);
        let in_turn = minutes(&[(0, 2.0), (10, 2.0), (20, 2.0)]);
        let rate = rate(&utilization, &in_turn).unwrap();
        assert!((rate - 0.09).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn a_window_that_resets_while_measured_counts_only_its_rises() {
        let utilization = minutes(&[(0, 0.95), (10, 0.98), (11, 0.0), (20, 0.03)]);
        let in_turn = minutes(&[(0, 1.0), (20, 1.0)]);
        let rate = rate(&utilization, &in_turn).unwrap();
        assert!((rate - 0.18).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn there_is_no_rate_without_enough_to_measure_by() {
        let one = minutes(&[(0, 1.0), (20, 1.0)]);
        // Too short a span.
        assert_eq!(rate(&minutes(&[(0, 0.1), (5, 0.2)]), &one), None);
        // Nothing in a turn.
        assert_eq!(
            rate(
                &minutes(&[(0, 0.1), (20, 0.2)]),
                &minutes(&[(0, 0.0), (20, 0.0)])
            ),
            None
        );
        // No rise.
        assert_eq!(rate(&minutes(&[(0, 0.1), (20, 0.1)]), &one), None);
        assert_eq!(rate(&[], &one), None);
    }

    fn measure(rate: Option<f64>) -> Measure {
        Measure {
            now: at(0),
            used: 0.4,
            resets_at: Some(at(120)),
            limited: false,
            rate,
            turn_time: Some(Duration::minutes(30)),
        }
    }

    const LATER: i64 = 24 * 60;

    #[test]
    fn the_target_is_whats_left_over_the_time_left_over_the_rate_capped_by_the_slots() {
        // 60% left over 2 hours is 30% an hour; at 10% an hour a session, 3.
        let pace = decide(&measure(Some(0.1)), 8, 2, Some(at(-30)), at(LATER));
        assert_eq!(pace.target, Some(3));
        assert_eq!(pace.waiting, None);
        let pace = decide(&measure(Some(0.1)), 8, 3, Some(at(-30)), at(LATER));
        assert_eq!(
            pace.waiting.as_deref(),
            Some("the window has room for 3 sessions")
        );
        assert_eq!(
            decide(&measure(Some(0.01)), 5, 0, None, at(LATER)).target,
            Some(5)
        );
        assert!(!decide(&measure(Some(0.1)), 8, 2, None, at(LATER)).last_window);
    }

    #[test]
    fn without_a_running_window_the_whole_of_the_next_one_is_left() {
        let measure = Measure {
            resets_at: None,
            used: 0.0,
            ..measure(Some(0.05))
        };
        // 100% over 5 hours is 20% an hour; at 5% a session, 4.
        assert_eq!(decide(&measure, 8, 0, None, at(LATER)).target, Some(4));
    }

    #[test]
    fn a_run_adds_one_session_at_most_every_ten_minutes() {
        let fast = measure(Some(0.01));
        assert!(
            decide(&fast, 8, 1, Some(at(-9)), at(LATER))
                .waiting
                .is_some()
        );
        assert_eq!(decide(&fast, 8, 1, Some(at(-10)), at(LATER)).waiting, None);
        // With nothing going, it starts one at once.
        assert_eq!(decide(&fast, 8, 0, Some(at(-1)), at(LATER)).waiting, None);
    }

    #[test]
    fn without_a_rate_it_runs_at_most_two() {
        let unmeasured = measure(None);
        assert_eq!(decide(&unmeasured, 8, 0, None, at(LATER)).waiting, None);
        assert_eq!(
            decide(&unmeasured, 8, 1, Some(at(-10)), at(LATER)).waiting,
            None
        );
        assert!(
            decide(&unmeasured, 8, 2, Some(at(-60)), at(LATER))
                .waiting
                .is_some()
        );
        assert_eq!(decide(&unmeasured, 8, 2, None, at(LATER)).target, None);
    }

    #[test]
    fn in_its_last_window_a_run_starts_only_what_the_window_sees_through() {
        // 60% left; at 10% an hour a session for half an hour, each needs 5%: with 12 going, a 13th would make 65%.
        let m = measure(Some(0.1));
        let ends = at(120);
        let room = decide(&m, 20, 10, Some(at(-60)), ends);
        assert!(room.last_window);
        // The target caps it first at 3; take the target out of it with a slow window to see the last window's rule.
        assert_eq!(
            room.waiting.as_deref(),
            Some("the window has room for 3 sessions")
        );
        let slow = Measure {
            resets_at: Some(at(10)),
            ..m.clone()
        };
        // 60% left over 10 minutes is 3.6 an hour: the target is the slots, 20.
        assert_eq!(decide(&slow, 20, 10, Some(at(-60)), at(10)).waiting, None);
        assert_eq!(
            decide(&slow, 20, 12, Some(at(-60)), at(10))
                .waiting
                .as_deref(),
            Some("what's left of its last window wouldn't see another session through")
        );
        // Not its last window: the same is no reason to wait.
        assert_eq!(
            decide(&slow, 20, 12, Some(at(-60)), at(LATER)).waiting,
            None
        );
        // With sessions holding slots it waits for them; with none, it's done.
        assert!(!decide(&slow, 20, 12, Some(at(-60)), at(10)).spent);
        let nearly_used = Measure {
            used: 0.97,
            ..slow.clone()
        };
        let spent = decide(&nearly_used, 20, 0, Some(at(-60)), at(10));
        assert!(spent.waiting.is_some() && spent.spent);
        assert!(!decide(&nearly_used, 20, 0, Some(at(-60)), at(LATER)).spent);
        // No finished session to go by yet: it goes by the target alone.
        let unknown = Measure {
            turn_time: None,
            ..slow
        };
        assert_eq!(
            decide(&unknown, 20, 12, Some(at(-60)), at(10)).waiting,
            None
        );
    }

    #[test]
    fn a_limited_account_or_full_slots_start_nothing() {
        let limited = Measure {
            limited: true,
            ..measure(Some(0.01))
        };
        assert!(decide(&limited, 8, 0, None, at(LATER)).waiting.is_some());
        assert!(
            decide(&measure(Some(0.01)), 2, 2, None, at(LATER))
                .waiting
                .is_some()
        );
    }

    /// A query API answering a range query for the utilization or the sessions in a turn with those of `series`.
    pub(crate) async fn query_api(series: Vec<Value>) -> String {
        let app = axum::Router::new().route(
            "/api/v1/query_range",
            get(move |Params(params): Params<HashMap<String, String>>| {
                let series = series.clone();
                async move {
                    let utilization = params["query"].contains("utilization");
                    let result: Vec<Value> = series
                        .into_iter()
                        .filter(|s| {
                            s["metric"]["__name__"]
                                .as_str()
                                .unwrap()
                                .contains("utilization")
                                == utilization
                        })
                        .collect();
                    axum::Json(json!({
                        "status": "success",
                        "data": {"resultType": "matrix", "result": result},
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        base
    }

    pub(crate) fn series(metric: Value, values: &[(i64, f64)]) -> Value {
        json!({
            "metric": metric,
            "values": values
                .iter()
                .map(|(m, v)| json!([at(*m).timestamp(), v.to_string()]))
                .collect::<Vec<_>>(),
        })
    }

    #[tokio::test]
    async fn the_rate_is_read_from_the_query_api_whichever_way_it_names_the_gauges() {
        let account = Uuid::now_v7();
        let other = Uuid::now_v7();
        let id = account.to_string();
        let base = query_api(vec![
            // As exported.
            series(
                json!({"__name__": "sloppod.quota.utilization", "sloppod.credential.id": id, "sloppod.quota.window": "five_hour"}),
                &[(0, 0.10), (10, 0.13), (20, 0.16)],
            ),
            series(
                json!({"__name__": "sloppod.quota.utilization", "sloppod.credential.id": id, "sloppod.quota.window": "seven_day"}),
                &[(0, 0.10), (20, 0.90)],
            ),
            series(
                json!({"__name__": "sloppod.quota.utilization", "sloppod.credential.id": other.to_string(), "sloppod.quota.window": "five_hour"}),
                &[(0, 0.10), (20, 0.90)],
            ),
            // Converted to Prometheus' naming.
            series(
                json!({"__name__": "sloppod_quota_sessions_in_turn", "sloppod_credential_id": id}),
                &[(0, 2.0), (10, 2.0), (20, 2.0)],
            ),
        ])
        .await;
        let http = reqwest::Client::new();
        let query = Query {
            http: &http,
            base: &base,
        };
        let rate = query.rate(account, at(20)).await.unwrap().unwrap();
        assert!((rate - 0.09).abs() < 1e-9, "{rate}");
        assert_eq!(query.rate(Uuid::now_v7(), at(20)).await.unwrap(), None);

        // Two series for the same account, e.g. from two of the runtime's replicas: the higher reading at each time.
        let base = query_api(vec![
            series(
                json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": id, "sloppod_quota_window": "five_hour", "instance": "a"}),
                &[(0, 0.10), (20, 0.13)],
            ),
            series(
                json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": id, "sloppod_quota_window": "five_hour", "instance": "b"}),
                &[(0, 0.10), (20, 0.16)],
            ),
            series(
                json!({"__name__": "sloppod.quota.sessions_in_turn", "sloppod.credential.id": id}),
                &[(0, 1.0), (20, 1.0)],
            ),
        ])
        .await;
        let rate = Query {
            http: &http,
            base: &base,
        }
        .rate(account, at(20))
        .await
        .unwrap()
        .unwrap();
        assert!((rate - 0.18).abs() < 1e-9, "{rate}");
    }

    #[tokio::test]
    async fn an_accounts_usage_is_each_window_and_its_sessions_in_a_turn() {
        let account = Uuid::now_v7();
        let id = account.to_string();
        let base = query_api(vec![
            series(
                json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": id, "sloppod_quota_window": "five_hour"}),
                &[(0, 0.5), (100, 0.9)],
            ),
            series(
                json!({"__name__": "sloppod_quota_utilization_ratio", "sloppod_credential_id": id, "sloppod_quota_window": "seven_day"}),
                &[(0, 0.30), (100, 0.42)],
            ),
            series(
                json!({"__name__": "sloppod.quota.sessions_in_turn", "sloppod.credential.id": id}),
                &[(0, 2.0), (100, 1.0)],
            ),
        ])
        .await;
        let http = reqwest::Client::new();
        let query = Query {
            http: &http,
            base: &base,
        };
        let (five_hour, seven_day, in_turn) = query.usage(account, at(0), at(100)).await.unwrap();
        assert_eq!(five_hour, minutes(&[(0, 0.5), (100, 0.9)]));
        assert_eq!(seven_day, minutes(&[(0, 0.30), (100, 0.42)]));
        assert_eq!(in_turn, minutes(&[(0, 2.0), (100, 1.0)]));
    }

    #[tokio::test]
    async fn a_query_api_that_fails_is_an_error() {
        let app = axum::Router::new().route(
            "/api/v1/query_range",
            get(|| async { axum::Json(json!({"status": "error", "error": "bad query"})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let http = reqwest::Client::new();
        let query = Query {
            http: &http,
            base: &base,
        };
        assert!(query.rate(Uuid::now_v7(), at(20)).await.is_err());
        let gone = Query {
            http: &http,
            base: "http://127.0.0.1:1",
        };
        assert!(gone.rate(Uuid::now_v7(), at(20)).await.is_err());
    }
}
