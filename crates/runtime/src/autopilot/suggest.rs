//! Suggesting a run before an account's weekly reset (ADR 32, step 4). Quota left in the weekly window when it resets
//! is lost, so when the reset is near and enough is left, the owner is offered a run on a graph whose autopilot hands
//! that account over, ending at the last window boundary before the reset. How much of the week its windows could use
//! is estimated from the account's quota gauges over the past week, read back through the metrics query API.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::pace::{self, Query, Reading};
use crate::AppState;

/// How far back the rates are read: a week holds every kind of use of the account, earlier runs among them.
const RATES_OVER: Duration = Duration::days(7);

/// The least a suggested run goes for: a run drains 20 minutes before its end, so a shorter one would do nothing.
const SHORTEST: Duration = Duration::minutes(30);
const _: () = assert!(SHORTEST.num_seconds() > super::SOONEST.num_seconds());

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

/// How fast sessions in a turn spend an account's windows, per hour each.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub five_hour: f64,
    pub seven_day: f64,
}

/// The rates from an account's five-hour and weekly utilization and its sessions in a turn over the same time: each
/// window's rise over the hours its sessions were in a turn. `None` without enough to go by: fewer than two readings
/// of either window, no time in a turn, or no rise of the five-hour window.
pub fn rates(five_hour: &[Reading], seven_day: &[Reading], in_turn: &[Reading]) -> Option<Rates> {
    if five_hour.len() < 2 || seven_day.len() < 2 {
        return None;
    }
    // Each reading of the sessions in a turn holds until the next.
    let hours: f64 = in_turn
        .windows(2)
        .map(|pair| pair[0].1 * (pair[1].0 - pair[0].0) / 3600.0)
        .sum();
    let rise = pace::rise(five_hour);
    (hours > 0.0 && rise > 0.0).then(|| Rates {
        five_hour: rise / hours,
        seven_day: pace::rise(seven_day) / hours,
    })
}

/// An account's [`rates`] over the [`RATES_OVER`] before `now`.
pub async fn read_rates(
    query: &Query<'_>,
    account: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Rates>> {
    let (five_hour, seven_day, in_turn) = query.usage(account, now - RATES_OVER, now).await?;
    Ok(rates(&five_hour, &seven_day, &in_turn))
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
    /// How much of the week those windows could use, from the account's past week; `None` when that can't be read
    /// or doesn't say.
    pub estimate: Option<f64>,
}

/// The runs suggested to the owner now, and when to look again.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Suggested {
    pub suggestions: Vec<Suggestion>,
    /// The next time the suggestions change by the clock alone, with no quota changing: an account's weekly reset
    /// comes within the prefs' hours, or a suggestion's run would be too short. A quota changing, such as a window
    /// resetting, changes them too.
    pub recheck_at: Option<DateTime<Utc>>,
}

/// The runs suggested to the owner now, one an account at most: on each Claude account whose weekly reset is within
/// their prefs' hours with at least their least left, and with no run going, on the first graph by name whose
/// settings hand it over, that has no run going and has a ready item marked unattended. None without a query API,
/// which a run on such an account needs.
pub async fn suggestions(state: &AppState, owner: &str) -> sqlx::Result<Suggested> {
    let Some(base) = pace::query_url(state) else {
        return Ok(Suggested::default());
    };
    let query = Query {
        http: &pace::HTTP,
        base,
    };
    suggested(&state.db, owner, Utc::now(), Some(&query)).await
}

/// [`suggestions`] at `now`, estimating through `query` when there is one.
pub async fn suggested(
    db: &PgPool,
    owner: &str,
    now: DateTime<Utc>,
    query: Option<&Query<'_>>,
) -> sqlx::Result<Suggested> {
    let prefs = prefs(db, owner).await?;
    if prefs.within_hours == 0 {
        return Ok(Suggested::default());
    }
    let within = Duration::hours(i64::from(prefs.within_hours));
    let mut suggestions = Vec::new();
    let mut recheck_at: Option<DateTime<Utc>> = None;
    let mut recheck = |at: DateTime<Utc>| recheck_at = Some(recheck_at.map_or(at, |r| r.min(at)));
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
        if weekly_reset <= now || left < prefs.least_left {
            continue;
        }
        if weekly_reset > now + within {
            recheck(weekly_reset - within);
            continue;
        }
        // The last boundary at or before the reset, so nothing of the next week is spent; none, and there's no
        // window to fill before it.
        let Some(ends_at) = pace::boundaries(now, five_hour_resets_at, weekly_reset).pop() else {
            continue;
        };
        if ends_at < now + SHORTEST {
            continue;
        }
        let Some((graph_id, graph_name, slots)) = graph_for(db, owner, quota.credential_id).await?
        else {
            continue;
        };
        let rates = match query {
            Some(query) => read_rates(query, quota.credential_id, now)
                .await
                .unwrap_or_else(|e| {
                    tracing::info!(account = %quota.credential_id, error = %format!("{e:#}"), "reading an account's rates for a suggestion");
                    None
                }),
            None => None,
        };
        let estimate = rates.map(|rates| {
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
        recheck(ends_at - SHORTEST);
        suggestions.push(Suggestion {
            account: quota.credential_id,
            graph_id,
            graph_name,
            weekly_reset,
            left,
            ends_at,
            windows: pace::boundaries(now, five_hour_resets_at, ends_at).len(),
            estimate,
        });
    }
    Ok(Suggested {
        suggestions,
        recheck_at,
    })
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

    fn readings(values: &[(i64, f64)]) -> Vec<Reading> {
        values
            .iter()
            .map(|(m, v)| (at(*m).timestamp() as f64, *v))
            .collect()
    }

    #[test]
    fn the_rates_are_each_windows_rise_over_the_hours_in_a_turn() {
        // Two sessions for two hours, then one for four: 8 hours. The five-hour window rose 0.6 and 0.4 across a
        // reset, the week 0.1.
        let five_hour = readings(&[(0, 0.2), (120, 0.8), (130, 0.0), (360, 0.4)]);
        let seven_day = readings(&[(0, 0.5), (360, 0.6)]);
        let in_turn = readings(&[(0, 2.0), (120, 1.0), (360, 1.0)]);
        let rates = rates(&five_hour, &seven_day, &in_turn).unwrap();
        assert!((rates.five_hour - 0.125).abs() < 1e-9, "{rates:?}");
        assert!((rates.seven_day - 0.0125).abs() < 1e-9, "{rates:?}");
    }

    #[test]
    fn there_are_no_rates_without_enough_to_go_by() {
        let window = readings(&[(0, 0.2), (60, 0.4)]);
        let one = readings(&[(0, 1.0), (60, 1.0)]);
        // A window with no readings, or one: not taken for spending nothing.
        assert_eq!(rates(&window, &[], &one), None);
        assert_eq!(rates(&window, &readings(&[(0, 0.3)]), &one), None);
        // No time in a turn, or no rise.
        assert_eq!(
            rates(&window, &window, &readings(&[(0, 0.0), (60, 0.0)])),
            None
        );
        let flat = readings(&[(0, 0.2), (60, 0.2)]);
        assert_eq!(rates(&flat, &window, &one), None);
    }
}
