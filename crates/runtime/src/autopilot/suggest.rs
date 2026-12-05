//! Suggesting a run before an account's weekly reset (ADR 32, step 4). Quota left in the weekly window when it resets
//! is lost, so when the reset is near and enough is left, the owner is offered a run on a graph whose autopilot hands
//! that account over, ending at the last window boundary before the reset. How much of the week its windows could use
//! is estimated from what the account's earlier runs spent, measured once each stopped.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::pace::{self, Query};
use crate::AppState;

/// How long after a run stopped the controller still tries to measure what it spent, should the query API fail.
const MEASURE_WITHIN: Duration = Duration::days(2);

/// How long after a run stopped it's measured: what it spent last has to have reached the metrics store.
const MEASURE_AFTER: Duration = Duration::minutes(3);

/// How many of the latest measured runs an estimate goes by.
const RUNS_ESTIMATED_FROM: i64 = 5;

/// The least a suggested run goes for: a run drains 20 minutes before its end, so a shorter one would do nothing.
const SHORTEST: Duration = Duration::minutes(30);

/// When the owner wants a run suggested.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Prefs {
    /// The weekly reset within this many hours; 0 for never.
    pub within_hours: i32,
    /// At least this much of the week left, 0 to 1.
    pub least_left: f64,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            within_hours: 24,
            least_left: 0.3,
        }
    }
}

pub async fn prefs(db: &PgPool, owner: &str) -> sqlx::Result<Prefs> {
    let row: Option<(i32, f64)> = sqlx::query_as(
        "select autopilot_suggest_hours, autopilot_suggest_left from user_settings where owner = $1",
    )
    .bind(owner)
    .fetch_optional(db)
    .await?;
    Ok(
        row.map_or_else(Prefs::default, |(within_hours, least_left)| Prefs {
            within_hours,
            least_left,
        }),
    )
}

/// `Err` says what's wrong with the prefs.
pub fn check_prefs(prefs: Prefs) -> Result<(), String> {
    if !(0..=7 * 24).contains(&prefs.within_hours) {
        return Err("autopilot_suggest_hours is 0 (never) to 168 hours".into());
    }
    if !(0.0..=1.0).contains(&prefs.least_left) {
        return Err("autopilot_suggest_left is 0 to 1".into());
    }
    Ok(())
}

/// Saves the owner's prefs, [`check_prefs`]ed.
pub async fn save_prefs(db: &PgPool, owner: &str, prefs: Prefs) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, autopilot_suggest_hours, autopilot_suggest_left) values ($1, $2, $3) \
         on conflict (owner) do update set autopilot_suggest_hours = $2, autopilot_suggest_left = $3, \
           updated_at = now()",
    )
    .bind(owner)
    .bind(prefs.within_hours)
    .bind(prefs.least_left)
    .execute(db)
    .await?;
    Ok(())
}

/// How fast sessions in a turn spend an account's windows, per hour each, from earlier runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub five_hour: f64,
    pub seven_day: f64,
}

/// The rates of the owner's latest measured runs on `account`, or on any of their accounts when it has none.
pub async fn rates(db: &PgPool, owner: &str, account: Uuid) -> sqlx::Result<Option<Rates>> {
    let summed = async |only_this_account: bool| -> sqlx::Result<Option<Rates>> {
        let row: (Option<f64>, Option<f64>, Option<f64>) = sqlx::query_as(
            "select sum(five_hour_rise), sum(seven_day_rise), sum(turn_hours) from ( \
               select five_hour_rise, seven_day_rise, turn_hours from autopilot_runs \
               where owner = $1 and (not $3 or account = $2) and measured_at is not null \
                 and turn_hours > 0 and five_hour_rise > 0 \
               order by stopped_at desc limit $4) latest",
        )
        .bind(owner)
        .bind(account)
        .bind(only_this_account)
        .bind(RUNS_ESTIMATED_FROM)
        .fetch_one(db)
        .await?;
        Ok(match row {
            (Some(five_hour), Some(seven_day), Some(hours)) if hours > 0.0 => Some(Rates {
                five_hour: five_hour / hours,
                seven_day: seven_day / hours,
            }),
            _ => None,
        })
    };
    match summed(true).await? {
        Some(rates) => Ok(Some(rates)),
        None => summed(false).await,
    }
}

/// How much of the week a run from `now` to `ends_at` could use, with `slots` sessions at `rates`: each five-hour
/// window up to what's left of it (all of it, but for the one running now) or as much as its sessions spend in it,
/// and each window's share of the week in proportion.
pub fn estimate(
    now: DateTime<Utc>,
    five_hour_used: f64,
    five_hour_resets_at: Option<DateTime<Utc>>,
    ends_at: DateTime<Utc>,
    slots: i64,
    rates: Rates,
) -> f64 {
    let mut ends = pace::boundaries(now, five_hour_resets_at, ends_at);
    if ends.is_empty() {
        ends.push(ends_at);
    }
    let running = five_hour_resets_at.is_some_and(|at| at > now);
    let mut start = now;
    let mut weekly = 0.0;
    for (i, end) in ends.into_iter().enumerate() {
        let room = if i == 0 && running {
            (1.0 - five_hour_used).max(0.0)
        } else {
            1.0
        };
        let hours = (end - start).num_seconds().max(0) as f64 / 3600.0;
        let used = room.min(slots as f64 * rates.five_hour * hours);
        weekly += used * rates.seven_day / rates.five_hour;
        start = end;
    }
    weekly
}

/// A run the runtime suggests to the owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub account: Uuid,
    pub graph_id: Uuid,
    pub graph_name: String,
    /// When the account's weekly window resets.
    pub weekly_reset: DateTime<Utc>,
    /// How much of the week is left, 0 to 1.
    pub left: f64,
    /// Where the suggested run ends: the last five-hour boundary before the reset.
    pub ends_at: DateTime<Utc>,
    /// How many five-hour windows it runs into.
    pub windows: usize,
    /// How much of the week those windows could use, from earlier runs; `None` with none measured.
    pub estimate: Option<f64>,
}

/// The runs suggested to the owner now, one an account at most: on each Claude account whose weekly reset is within
/// their prefs' hours with at least their least left, and with no run going, on the first graph by name whose
/// settings hand it over, that has no run going and has a ready item marked unattended. None without a query API,
/// which a run on such an account needs.
pub async fn suggestions(state: &AppState, owner: &str) -> sqlx::Result<Vec<Suggestion>> {
    if pace::query_url(state).is_none() {
        return Ok(Vec::new());
    }
    suggested(&state.db, owner, Utc::now()).await
}

/// [`suggestions`] at `now`, on a deployment with a query API.
pub async fn suggested(
    db: &PgPool,
    owner: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<Suggestion>> {
    let prefs = prefs(db, owner).await?;
    if prefs.within_hours == 0 {
        return Ok(Vec::new());
    }
    let mut suggested = Vec::new();
    for quota in crate::quota::list(db, owner, now).await? {
        if quota.kind != crate::credentials::CLAUDE {
            continue;
        }
        let (week_used, weekly_reset) = pace::window(Some(&quota), "seven_day");
        let (five_hour_used, five_hour_resets_at) = pace::window(Some(&quota), "five_hour");
        let Some(weekly_reset) = weekly_reset else {
            continue;
        };
        let left = (1.0 - week_used).clamp(0.0, 1.0);
        if weekly_reset <= now
            || weekly_reset > now + Duration::hours(i64::from(prefs.within_hours))
            || left < prefs.least_left
        {
            continue;
        }
        let ends_at = pace::snap(now, five_hour_resets_at, weekly_reset);
        if ends_at < now + SHORTEST {
            continue;
        }
        let Some((graph_id, graph_name, slots)) = graph_for(db, owner, quota.credential_id).await?
        else {
            continue;
        };
        let estimate = rates(db, owner, quota.credential_id).await?.map(|rates| {
            estimate(
                now,
                five_hour_used,
                five_hour_resets_at,
                ends_at,
                i64::from(slots),
                rates,
            )
            .min(left)
        });
        suggested.push(Suggestion {
            account: quota.credential_id,
            graph_id,
            graph_name,
            weekly_reset,
            left,
            ends_at,
            windows: pace::boundaries(now, five_hour_resets_at, ends_at)
                .len()
                .max(1),
            estimate,
        });
    }
    Ok(suggested)
}

/// The graph a run on `account` would go on: the first of the owner's by name whose settings hand it over, with no
/// run going on it or the account, and a ready item marked unattended. Its id, name and slots.
async fn graph_for(
    db: &PgPool,
    owner: &str,
    account: Uuid,
) -> sqlx::Result<Option<(Uuid, String, i32)>> {
    let graphs: Vec<(Uuid, String, i32)> = sqlx::query_as(
        "select g.id, g.name, s.slots from autopilot_settings s join work_graphs g on g.id = s.graph_id \
         where g.owner = $1 and s.account = $2 \
           and not exists (select 1 from autopilot_runs r where r.stopped_at is null \
             and (r.graph_id = g.id or r.account = $2)) \
         order by g.name",
    )
    .bind(owner)
    .bind(account)
    .fetch_all(db)
    .await?;
    for (graph, name, slots) in graphs {
        let ready = crate::work::frontier(db, owner, graph)
            .await?
            .unwrap_or_default();
        if ready.iter().any(|item| item.unattended) {
            return Ok(Some((graph, name, slots)));
        }
    }
    Ok(None)
}

/// Measures what the runs on accounts with windows that stopped lately spent: the rise of the five-hour and weekly
/// utilization over each, read back from the quota gauges, and its sessions' time in a turn. One the query API can't
/// answer for is tried again at the next pass, for [`MEASURE_WITHIN`].
pub async fn measure_stopped(state: &AppState) -> anyhow::Result<()> {
    let Some(base) = pace::query_url(state) else {
        return Ok(());
    };
    let now = Utc::now();
    let stopped: Vec<(Uuid, Uuid, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "select r.id, r.account, r.started_at, r.stopped_at from autopilot_runs r \
         join credentials c on c.id = r.account \
         where r.measured_at is null and r.stopped_at between $1 and $2 and c.kind <> $3",
    )
    .bind(now - MEASURE_WITHIN)
    .bind(now - MEASURE_AFTER)
    .bind(crate::credentials::ENDPOINT)
    .fetch_all(&state.db)
    .await?;
    let query = Query {
        http: &pace::HTTP,
        base,
    };
    for (run, account, started_at, stopped_at) in stopped {
        let (five_hour, seven_day) = match query.rises(account, started_at, stopped_at).await {
            Ok(rises) => rises,
            Err(e) => {
                tracing::warn!(run = %run, error = %format!("{e:#}"), "measuring what an autopilot run spent");
                continue;
            }
        };
        record(&state.db, run, five_hour, seven_day).await?;
    }
    Ok(())
}

/// Records what a run spent, with its sessions' time in a turn.
pub async fn record(db: &PgPool, run: Uuid, five_hour: f64, seven_day: f64) -> sqlx::Result<()> {
    sqlx::query(
        "update autopilot_runs set five_hour_rise = $2, seven_day_rise = $3, measured_at = now(), \
           turn_hours = (select coalesce(sum(turn_seconds), 0)::float8 / 3600 from autopilot_run_sessions \
                         where run_id = $1) \
         where id = $1",
    )
    .bind(run)
    .bind(five_hour)
    .bind(seven_day)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
    }

    // 10% of the five-hour window an hour a session, and each full window a tenth of the week.
    const RATES: Rates = Rates {
        five_hour: 0.1,
        seven_day: 0.01,
    };

    #[test]
    fn each_window_uses_its_share_of_the_week() {
        // Two whole windows, with sessions enough to fill them: a tenth of the week each.
        let weekly = estimate(at(0), 0.0, None, at(600), 4, RATES);
        assert!((weekly - 0.2).abs() < 1e-9, "{weekly}");
        // One running, 60% used with two hours left, then one whole one: 0.04 and 0.1.
        let weekly = estimate(at(0), 0.6, Some(at(120)), at(420), 4, RATES);
        assert!((weekly - 0.14).abs() < 1e-9, "{weekly}");
    }

    #[test]
    fn fewer_slots_than_fill_a_window_use_less_of_it() {
        // One session spends half a window in five hours.
        let weekly = estimate(at(0), 0.0, None, at(600), 1, RATES);
        assert!((weekly - 0.1).abs() < 1e-9, "{weekly}");
    }

    #[test]
    fn an_end_before_the_first_boundary_is_part_of_a_window() {
        // An hour of the running window, 20% left, two sessions: 20% of the window, a fiftieth of the week.
        let weekly = estimate(at(0), 0.8, Some(at(120)), at(60), 2, RATES);
        assert!((weekly - 0.02).abs() < 1e-9, "{weekly}");
    }
}
