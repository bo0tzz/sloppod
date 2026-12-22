//! Suggesting a run before an account's weekly reset (ADR 32, step 4). Quota left in the weekly window when it resets
//! is lost, so when the reset is near and any of it is left, the owner is offered a run on a graph whose autopilot hands
//! that account over, ending at the last window boundary before the reset. How much of the week it could use is
//! estimated from the account's quota gauges and its sessions' spend over the past week, read back through the metrics
//! query API, as pacing reads them, and from how much work the graph has for it.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::pace::{self, Query, Reading, Spent};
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
}

impl Default for Prefs {
    fn default() -> Self {
        Self { within_hours: 24 }
    }
}

pub async fn prefs(db: &PgPool, owner: &str) -> sqlx::Result<Prefs> {
    let row: Option<(i32,)> =
        sqlx::query_as("select autopilot_suggest_hours from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.map_or_else(Prefs::default, |(within_hours,)| Prefs { within_hours }))
}

/// `Err` says what's wrong with the prefs.
pub fn check_prefs(prefs: Prefs) -> Result<(), String> {
    if !(0..=7 * 24).contains(&prefs.within_hours) {
        return Err("autopilot_suggest_hours is 0 (never) to 168 hours".into());
    }
    Ok(())
}

/// Saves the owner's prefs, [`check_prefs`]ed.
pub async fn save_prefs(db: &PgPool, owner: &str, prefs: Prefs) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, autopilot_suggest_hours) values ($1, $2) \
         on conflict (owner) do update set autopilot_suggest_hours = $2, updated_at = now()",
    )
    .bind(owner)
    .bind(prefs.within_hours)
    .execute(db)
    .await?;
    Ok(())
}

/// How fast a session holding one of a run's slots spends one of the account's windows, and how fast the account's
/// other use does, in utilization per hour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub per_slot: f64,
    pub others: f64,
}

/// What a suggested run's estimate goes by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub five_hour: Rate,
    pub seven_day: Rate,
    /// How much of the week a session takes to see an item through, from the owner's finished autopilot sessions;
    /// `None` without any.
    pub need: Option<f64>,
}

/// What's read of an account from the query API for its [`Rates`]: its five-hour and weekly utilization, the slots
/// taken of its runs, and what every session spent.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    /// How far apart the readings are, in seconds, when there are any.
    pub step: f64,
    pub five_hour: Vec<Reading>,
    pub seven_day: Vec<Reading>,
    pub slots_taken: Vec<Reading>,
    pub spent: Vec<Spent>,
}

/// One of the owner's autopilot sessions that has finished: its id, and the hours it held a slot.
pub type Finished = (Uuid, f64);

/// An account's [`Rates`] from its `usage`, the sessions of its runs (`autopilot`) and the owner's `finished` autopilot
/// sessions: by spend ([`by_spend`]) where the account's spend is fitted, by slots ([`by_slots`]) otherwise.
pub fn rates(
    usage: &Usage,
    account: Uuid,
    autopilot: &HashSet<Uuid>,
    finished: &[Finished],
) -> Option<Rates> {
    by_spend(usage, account, autopilot, finished).or_else(|| by_slots(usage, finished))
}

/// The [`Rates`] by the account's [`pace::fit`] of each window to its sessions' spend, as pacing goes by: a session's
/// rate is what the run's sessions spent per hour of slots taken, in window by the fit; the other use is the fit's
/// baseline and what the account's other sessions spent per hour; and a session's need is what the finished ones
/// spent on average, in week. Over the readings from the first spend stamped with an account on, so the spend and the
/// time it's over agree. `None` without a fit of both windows, or the [`pace::per_slot`] it needs.
fn by_spend(
    usage: &Usage,
    account: Uuid,
    autopilot: &HashSet<Uuid>,
    finished: &[Finished],
) -> Option<Rates> {
    let five_hour = pace::fit_spent(&usage.five_hour, &usage.spent, account)?;
    let seven_day = pace::fit_spent(&usage.seven_day, &usage.spent, account)?;
    let stamped = pace::stamped(&usage.five_hour, &usage.spent);
    let (from, to) = (stamped.first()?.0, stamped.last()?.0);
    let slots_taken: Vec<Reading> = usage
        .slots_taken
        .iter()
        .copied()
        .filter(|(at, _)| *at >= from && *at <= to)
        .collect();
    let (mut runs, mut others) = (0.0, 0.0);
    let mut totals: HashMap<Uuid, f64> = HashMap::new();
    for series in &usage.spent {
        if let Some(session) = series.session {
            *totals.entry(session).or_default() += series.total();
        }
        if series.account != Some(account) {
            continue;
        }
        let dollars: f64 = series
            .steps
            .iter()
            .filter(|(at, _)| *at > from && *at <= to)
            .map(|(_, dollars)| dollars)
            .sum();
        if series.session.is_some_and(|id| autopilot.contains(&id)) {
            runs += dollars;
        } else {
            others += dollars;
        }
    }
    let slot_hours = held(usage, &slots_taken);
    if slot_hours * 3600.0 < pace::LEAST_MEASURED.num_seconds() as f64 || runs <= 0.0 {
        return None;
    }
    let per_slot = runs / slot_hours;
    let hours = (to - from) / 3600.0;
    let rate = |fit: &pace::Fit| Rate {
        per_slot: fit.per_dollar * per_slot,
        others: fit.baseline + fit.per_dollar * others / hours,
    };
    let spent: Vec<f64> = finished
        .iter()
        .filter_map(|(id, _)| totals.get(id).copied())
        .filter(|total| *total > 0.0)
        .collect();
    Some(Rates {
        five_hour: rate(&five_hour),
        seven_day: rate(&seven_day),
        need: (!spent.is_empty())
            .then(|| seven_day.per_dollar * spent.iter().sum::<f64>() / spent.len() as f64),
    })
}

/// The [`Rates`] without a fit: each window's whole rise (every step up) over the hours sessions held the account's
/// runs' slots, which counts all of its use as theirs, and a session's need is the weekly rate times how long the
/// finished ones held a slot on average. `None` with fewer than two readings of either window, no slots held, or no
/// rise of the five-hour window.
fn by_slots(usage: &Usage, finished: &[Finished]) -> Option<Rates> {
    if usage.five_hour.len() < 2 || usage.seven_day.len() < 2 {
        return None;
    }
    let hours = held(usage, &usage.slots_taken);
    let rise = pace::rise(&usage.five_hour);
    if hours <= 0.0 || rise <= 0.0 {
        return None;
    }
    let seven_day = pace::rise(&usage.seven_day) / hours;
    let held: Vec<f64> = finished
        .iter()
        .map(|(_, held)| *held)
        .filter(|held| *held > 0.0)
        .collect();
    Some(Rates {
        five_hour: Rate {
            per_slot: rise / hours,
            others: 0.0,
        },
        seven_day: Rate {
            per_slot: seven_day,
            others: 0.0,
        },
        need: (!held.is_empty()).then(|| seven_day * held.iter().sum::<f64>() / held.len() as f64),
    })
}

/// The hours sessions held the account's runs' slots over `slots_taken`, read in `usage`: each reading holds until the
/// next, but for a step at most, as the gauge is only exported while a run goes and a gap in it is time with none.
fn held(usage: &Usage, slots_taken: &[Reading]) -> f64 {
    pace::slot_hours_within(slots_taken, usage.step)
}

/// An account's [`Usage`] over the [`RATES_OVER`] before `now`, read again every [`pace::FIT_KEPT`]: it holds a week
/// of every session's spend.
async fn usage(query: &Query<'_>, account: Uuid, now: DateTime<Utc>) -> anyhow::Result<Usage> {
    type ReadAt = (DateTime<Utc>, Usage);
    static READ: LazyLock<Mutex<HashMap<Uuid, ReadAt>>> = LazyLock::new(Default::default);
    if let Some((at, usage)) = READ.lock().unwrap().get(&account)
        && now >= *at
        && now < *at + pace::FIT_KEPT
    {
        return Ok(usage.clone());
    }
    let start = now - RATES_OVER;
    let usage = Usage {
        step: pace::step(start, now) as f64,
        five_hour: query
            .readings(pace::UTILIZATION, account, Some("five_hour"), start, now)
            .await?,
        seven_day: query
            .readings(pace::UTILIZATION, account, Some("seven_day"), start, now)
            .await?,
        slots_taken: query
            .readings(pace::SLOTS_TAKEN, account, None, start, now)
            .await?,
        spent: query.spent(None, start, now).await?,
    };
    READ.lock().unwrap().insert(account, (now, usage.clone()));
    Ok(usage)
}

/// The sessions of the account's runs that went in the week before `now`, and the owner's autopilot sessions added in
/// it that have finished, their work landed.
async fn sessions(
    db: &PgPool,
    owner: &str,
    account: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<(HashSet<Uuid>, Vec<Finished>)> {
    let since = now - RATES_OVER;
    let autopilot: Vec<Uuid> = sqlx::query_scalar(
        "select r.session_id from autopilot_run_sessions r join autopilot_runs a on a.id = r.run_id \
         where a.account = $1 and (a.stopped_at is null or a.stopped_at > $2)",
    )
    .bind(account)
    .bind(since)
    .fetch_all(db)
    .await?;
    let finished: Vec<Finished> = sqlx::query_as(
        "select r.session_id, sum(r.slot_seconds)::float8 / 3600 from autopilot_run_sessions r \
         join sessions s on s.id = r.session_id join autopilot_runs a on a.id = r.run_id \
         where s.settled_at is not null and a.owner = $1 and r.added_at > $2 \
         group by r.session_id",
    )
    .bind(owner)
    .bind(since)
    .fetch_all(db)
    .await?;
    Ok((autopilot.into_iter().collect(), finished))
}

/// How much of the week a run's windows could use from `now` to `ends_at`, with `slots` sessions at `rates`: each
/// five-hour window up to what's left of it (all of it, but for the one running now) less what the account's other
/// use takes over its hours, or as much as its sessions spend in it if that's less, and each window's share of the
/// week in proportion.
pub fn estimate(
    now: DateTime<Utc>,
    five_hour_used: f64,
    five_hour_resets_at: Option<DateTime<Utc>>,
    ends_at: DateTime<Utc>,
    slots: i64,
    rates: &Rates,
) -> f64 {
    let mut ends = pace::boundaries(now, five_hour_resets_at, ends_at);
    // An end that isn't a boundary, such as a held reset's expiry, goes into the window it falls in too.
    if ends.last() != Some(&ends_at) {
        ends.push(ends_at);
    }
    let running = five_hour_resets_at.is_some_and(|at| at > now);
    let (five_hour, seven_day) = (rates.five_hour, rates.seven_day);
    let mut start = now;
    let mut weekly = 0.0;
    for (i, end) in ends.into_iter().enumerate() {
        let room = if i == 0 && running {
            (1.0 - five_hour_used).max(0.0)
        } else {
            1.0
        };
        let hours = (end - start).num_seconds().max(0) as f64 / 3600.0;
        let room = (room - five_hour.others * hours).max(0.0);
        let used = room.min(slots as f64 * five_hour.per_slot * hours);
        weekly += used * seven_day.per_slot / five_hour.per_slot;
        start = end;
    }
    weekly
}

/// What a suggested run's estimate is the least of, each in week.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Caps {
    /// What the run's windows could use: [`estimate`].
    pub windows: f64,
    /// What's left of the week less what the account's other use takes of it until the run's end.
    pub week: f64,
    /// The work there is for the run: its ready items, each a session's need; `None` without a need to go by.
    pub work: Option<f64>,
    /// The one the estimate is: the least, the first of them on a tie.
    pub binding: Cap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cap {
    Windows,
    Week,
    Work,
}

impl Caps {
    pub fn estimate(&self) -> f64 {
        match self.binding {
            Cap::Windows => self.windows,
            Cap::Week => self.week,
            Cap::Work => self.work.unwrap_or(f64::INFINITY),
        }
    }
}

/// A run's [`estimate`] `windows`, capped by what's `left` of the week less what the account's other use takes of it
/// over the run's `hours`, and by the work there is for it: `ready` items, each a session's need. Without a need to
/// go by, the work doesn't cap it.
pub fn caps(windows: f64, left: f64, hours: f64, ready: i64, rates: &Rates) -> Caps {
    let week = (left - rates.seven_day.others * hours).max(0.0);
    let work = rates.need.map(|need| ready as f64 * need);
    let binding = if work.is_some_and(|work| work < windows.min(week)) {
        Cap::Work
    } else if week < windows {
        Cap::Week
    } else {
        Cap::Windows
    };
    Caps {
        windows,
        week,
        work,
        binding,
    }
}

/// A run's [`caps`] from `now` to `ends_at`, with the account's five-hour window as it stands (`five_hour`: used, and
/// when it resets), `left` of its week, and the graph's slots and ready items (`graph`).
pub fn project(
    now: DateTime<Utc>,
    five_hour: (f64, Option<DateTime<Utc>>),
    left: f64,
    ends_at: DateTime<Utc>,
    graph: (i64, i64),
    rates: &Rates,
) -> Caps {
    let (used, resets_at) = five_hour;
    let (slots, ready) = graph;
    let windows = estimate(now, used, resets_at, ends_at, slots, rates);
    let hours = (ends_at - now).num_seconds() as f64 / 3600.0;
    caps(windows, left, hours, ready, rates)
}

/// An account's [`Rates`] at `now`, read through `query`; `None` when reading its usage fails or it doesn't say.
pub async fn account_rates(
    db: &PgPool,
    query: &Query<'_>,
    owner: &str,
    account: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Rates>> {
    let usage = match usage(query, account, now).await {
        Ok(usage) => usage,
        Err(e) => {
            tracing::info!(%account, error = %format!("{e:#}"), "reading an account's usage for an estimate");
            return Ok(None);
        }
    };
    let (autopilot, finished) = sessions(db, owner, account, now).await?;
    Ok(rates(&usage, account, &autopilot, &finished))
}

/// A run the runtime suggests to the owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub account: Uuid,
    pub graph_id: Uuid,
    pub graph_name: String,
    /// When the account's weekly window resets; `None` only on a run until a held reset expires, when it isn't known.
    pub weekly_reset: Option<DateTime<Utc>>,
    /// How much of the week is left, 0 to 1.
    pub left: f64,
    /// What the run ends by: the weekly reset, or a held reset's expiry.
    pub until: SuggestedEnd,
    /// Where the suggested run ends: the last five-hour boundary before the weekly reset, or when a held reset
    /// expires.
    pub ends_at: DateTime<Utc>,
    /// How many of the account's resets expire at `ends_at`; 0 for a run until the weekly reset.
    pub resets_expiring: u32,
    /// How many five-hour windows it runs into.
    pub windows: usize,
    /// How much of the week those windows could use, from the account's past week: the least of its `caps`; `None`
    /// when that can't be read or doesn't say.
    pub estimate: Option<f64>,
    /// What the estimate is the least of; `None` with it.
    pub caps: Option<Caps>,
    /// What the caps go by: the graph's slots and the items a run could start, and in week, how much a session
    /// holding a slot uses an hour, how much the account's other use does, and how much a session takes to see an
    /// item through. The rates are `None` without an estimate, and the need without finished sessions to go by.
    pub slots: i32,
    pub ready: i64,
    pub rate_per_session: Option<f64>,
    pub other_use_per_hour: Option<f64>,
    pub need: Option<f64>,
}

/// What a suggested run ends by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedEnd {
    /// The account's weekly reset, where what's left of its week is lost.
    WeeklyReset,
    /// A reset of its limits the account holds expiring, where it's lost unless the owner has used it.
    ResetExpiry,
}

/// The runs suggested to the owner now, and when to look again.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Suggested {
    pub suggestions: Vec<Suggestion>,
    /// The next time the suggestions change by the clock alone, with no quota changing: an account's weekly reset or
    /// a held reset's expiry comes within the prefs' hours, or a suggestion's run would be too short. A quota
    /// changing, such as a window resetting, changes them too.
    pub recheck_at: Option<DateTime<Utc>>,
}

/// The runs suggested to the owner now, one an account at most: on each Claude account whose weekly reset is within
/// their prefs' hours with any of the week left, and with no run going, on the first graph by name whose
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
        // Unknown between a weekly reset and the next report; a held reset's expiry is still worth suggesting then.
        let weekly_reset = weekly_reset.filter(|at| *at > now);
        let left = (1.0 - week_used).clamp(0.0, 1.0);
        // Until the weekly reset: the last boundary at or before it, so nothing of the next week is spent; none, and
        // there's no window to fill before it.
        let weekly = match weekly_reset {
            Some(_) if left <= 0.0 => None,
            None => None,
            Some(reset) if reset > now + within => {
                recheck(reset - within);
                None
            }
            Some(reset) => pace::boundaries(now, five_hour_resets_at, reset)
                .pop()
                .filter(|ends_at| *ends_at >= now + SHORTEST)
                .map(|ends_at| (SuggestedEnd::WeeklyReset, ends_at, 0)),
        };
        // Until a held reset expires: what's left of the week may be nothing, as a reset can refill it too.
        let expiry = pace::expiries_offered(now, &pace::held(Some(&quota), now))
            .into_iter()
            .find(|(at, _)| *at >= now + SHORTEST)
            .and_then(|(at, count)| {
                if at > now + within {
                    recheck(at - within);
                    None
                } else {
                    Some((SuggestedEnd::ResetExpiry, at, count))
                }
            });
        // The sooner, as what's lost then is lost first.
        let Some((until, ends_at, resets_expiring)) = [weekly, expiry]
            .into_iter()
            .flatten()
            .min_by_key(|(_, ends_at, _)| *ends_at)
        else {
            continue;
        };
        let Some((graph_id, graph_name, slots, ready)) =
            graph_for(db, owner, quota.credential_id).await?
        else {
            continue;
        };
        let rates = match query {
            Some(query) => account_rates(db, query, owner, quota.credential_id, now).await?,
            None => None,
        };
        // None past the weekly reset, where the week cap would be the wrong week's, or when that isn't known.
        let caps = rates
            .filter(|_| weekly_reset.is_some_and(|reset| ends_at <= reset))
            .map(|rates| {
                project(
                    now,
                    (five_hour_used, five_hour_resets_at),
                    left,
                    ends_at,
                    (i64::from(slots), ready),
                    &rates,
                )
            });
        recheck(ends_at - SHORTEST);
        let boundaries = pace::boundaries(now, five_hour_resets_at, ends_at);
        // A reset's expiry falls inside a window, which the run goes into as well.
        let windows = boundaries.len() + usize::from(boundaries.last() != Some(&ends_at));
        suggestions.push(Suggestion {
            account: quota.credential_id,
            graph_id,
            graph_name,
            weekly_reset,
            left,
            until,
            ends_at,
            resets_expiring,
            windows,
            estimate: caps.map(|caps| caps.estimate()),
            caps,
            slots,
            ready,
            rate_per_session: rates.map(|rates| rates.seven_day.per_slot),
            other_use_per_hour: rates.map(|rates| rates.seven_day.others),
            need: rates.and_then(|rates| rates.need),
        });
    }
    Ok(Suggested {
        suggestions,
        recheck_at,
    })
}

/// The graph a run on `account` would go on: the first of the owner's by name whose settings hand it over, with no
/// run going on it or the account, and a ready item marked unattended. Its id, name and slots, and how many items it
/// has that a run could start, now or once what they wait on is done: open, marked unattended, with no open parts.
async fn graph_for(
    db: &PgPool,
    owner: &str,
    account: Uuid,
) -> sqlx::Result<Option<(Uuid, String, i32, i64)>> {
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
            return Ok(Some((graph, name, slots, ready_items(db, graph).await?)));
        }
    }
    Ok(None)
}

/// How many of the graph's items a run could start, now or once what they wait on is done: open, marked unattended,
/// with no open parts.
pub async fn ready_items(db: &PgPool, graph: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "select count(*) from work_items i where i.graph_id = $1 and i.state = 'open' and i.unattended \
           and not exists (select 1 from work_items p where p.parent_id = i.id \
             and p.state in ('open', 'active'))",
    )
    .bind(graph)
    .fetch_one(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
    }

    // 10% of the five-hour window an hour a session, and each full window a tenth of the week, with no other use.
    const RATES: Rates = Rates {
        five_hour: Rate {
            per_slot: 0.1,
            others: 0.0,
        },
        seven_day: Rate {
            per_slot: 0.01,
            others: 0.0,
        },
        need: None,
    };

    #[test]
    fn each_window_uses_its_share_of_the_week() {
        // Two whole windows, with sessions enough to fill them: a tenth of the week each.
        let weekly = estimate(at(0), 0.0, None, at(600), 4, &RATES);
        assert!((weekly - 0.2).abs() < 1e-9, "{weekly}");
        // One running, 60% used with two hours left, then one whole one: 0.04 and 0.1.
        let weekly = estimate(at(0), 0.6, Some(at(120)), at(420), 4, &RATES);
        assert!((weekly - 0.14).abs() < 1e-9, "{weekly}");
    }

    #[test]
    fn fewer_slots_than_fill_a_window_use_less_of_it() {
        // One session spends half a window in five hours.
        let weekly = estimate(at(0), 0.0, None, at(600), 1, &RATES);
        assert!((weekly - 0.1).abs() < 1e-9, "{weekly}");
    }

    #[test]
    fn an_end_before_the_first_boundary_is_part_of_a_window() {
        // An hour of the running window, 20% left, two sessions: 20% of the window, a fiftieth of the week.
        let weekly = estimate(at(0), 0.8, Some(at(120)), at(60), 2, &RATES);
        assert!((weekly - 0.02).abs() < 1e-9, "{weekly}");
    }

    #[test]
    fn the_accounts_other_use_comes_off_each_window_and_the_week() {
        // Other use takes 6% of the five-hour window an hour, 30% of a window: the run gets 70% of each.
        let rates = Rates {
            five_hour: Rate {
                per_slot: 0.1,
                others: 0.06,
            },
            seven_day: Rate {
                per_slot: 0.01,
                others: 0.005,
            },
            need: None,
        };
        let weekly = estimate(at(0), 0.0, None, at(600), 4, &rates);
        assert!((weekly - 0.14).abs() < 1e-9, "{weekly}");
        // With 12% of the week left, the other use takes 5% of it over the 10 hours.
        let caps = caps(weekly, 0.12, 10.0, 5, &rates);
        assert!((caps.week - 0.07).abs() < 1e-9, "{caps:?}");
        assert_eq!((caps.work, caps.binding), (None, Cap::Week));
        assert!((caps.estimate() - 0.07).abs() < 1e-9, "{caps:?}");
    }

    #[test]
    fn the_estimate_is_capped_by_the_work_there_is() {
        let rates = Rates {
            need: Some(0.01),
            ..RATES
        };
        // One ready item: one session's need. Thirty: more than the windows could use. Without a need to go by, the
        // windows alone.
        let one = caps(0.2, 0.5, 10.0, 1, &rates);
        assert_eq!(one.binding, Cap::Work);
        assert!((one.estimate() - 0.01).abs() < 1e-9, "{one:?}");
        let thirty = caps(0.2, 0.5, 10.0, 30, &rates);
        assert_eq!(thirty.binding, Cap::Windows);
        assert!((thirty.work.unwrap() - 0.3).abs() < 1e-9, "{thirty:?}");
        assert!((thirty.estimate() - 0.2).abs() < 1e-9, "{thirty:?}");
        let unknown = caps(0.2, 0.5, 10.0, 1, &RATES);
        assert_eq!((unknown.work, unknown.binding), (None, Cap::Windows));
        assert!((unknown.estimate() - 0.2).abs() < 1e-9, "{unknown:?}");
    }

    fn readings(values: &[(i64, f64)]) -> Vec<Reading> {
        values
            .iter()
            .map(|(m, v)| (at(*m).timestamp() as f64, *v))
            .collect()
    }

    /// 31 hours of an account like the one of 2026-12-06 (session 534bb07a): its five-hour window rose 3.9 and its
    /// week 0.4, with two runs' sessions holding slots for 13 of those hours (two for 5.5 hours, and after a gap with no
    /// run, which the gauge has no readings for, one for 2) and spending $8 an hour each, the account's other sessions
    /// $4.40 an hour, and use outside sloppod 5% of the window an hour. A dollar takes 1% of the window and 0.105% of
    /// the week. The window's resets are left out.
    fn a_day_and_a_half() -> (Usage, Uuid, Uuid) {
        let (account, run_session, other_session) =
            (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let (mut five_hour, mut seven_day, mut slots_taken) = (vec![], vec![], vec![]);
        let (mut run_spent, mut other_spent) = (vec![], vec![]);
        let (mut five, mut seven) = (0.2, 0.5);
        for k in 0..=62 {
            let minutes = k * 30;
            five_hour.push((minutes, five));
            seven_day.push((minutes, seven));
            let slots = match k {
                40..=50 => 2.0,
                58.. => 1.0,
                _ => 0.0,
            };
            if slots > 0.0 {
                slots_taken.push((minutes, slots));
            }
            if k == 62 {
                break;
            }
            let (run, other) = (4.0 * slots, [0.0, 2.0, 5.0, 1.0, 3.0][k as usize % 5]);
            run_spent.push((minutes + 30, run));
            other_spent.push((minutes + 30, other));
            five += 0.01 * (run + other) + 0.05 * 0.5;
            seven += 0.00105 * (run + other) + 0.005 * 0.5;
        }
        let spent = |session, steps: &[(i64, f64)]| Spent {
            session: Some(session),
            account: Some(account),
            endpoint: None,
            steps: readings(steps),
        };
        let usage = Usage {
            step: 1800.0,
            five_hour: readings(&five_hour),
            seven_day: readings(&seven_day),
            slots_taken: readings(&slots_taken),
            spent: vec![
                spent(run_session, &run_spent),
                spent(other_session, &other_spent),
            ],
        };
        (usage, account, run_session)
    }

    #[test]
    fn the_rates_go_by_the_spend_fit_and_charge_a_run_only_for_whats_left_of_each_window() {
        let (usage, account, run_session) = a_day_and_a_half();
        assert!((pace::rise(&usage.five_hour) - 3.93).abs() < 0.01);
        let fitted = rates(&usage, account, &HashSet::from([run_session]), &[]).unwrap();
        // A session 8% of the window an hour, as pacing measured (6–10%), where the rise over the hours in a turn said
        // 25%; the other use 9.4%. Held on over the gap between the runs, the slots would make it 5%.
        assert!(
            (fitted.five_hour.per_slot - 0.08).abs() < 1e-6,
            "{fitted:?}"
        );
        assert!(
            (fitted.five_hour.others - 0.0939).abs() < 1e-3,
            "{fitted:?}"
        );
        assert!(
            (fitted.seven_day.per_slot - 0.0084).abs() < 1e-6,
            "{fitted:?}"
        );
        // Two slots fill none of a window: 47% of each goes to the other use, and the run gets about 5.6% of the
        // week a window, where by the time in a turn it was charged 10.5%.
        let window = estimate(at(0), 0.0, None, at(300), 2, &fitted);
        assert!((0.05..0.06).contains(&window), "{window}");
        // A finished session that spent $4 (on another account, which the fits leave out) needs 0.42% of the week.
        let finished = Uuid::now_v7();
        let mut usage = usage;
        usage.spent.push(Spent {
            session: Some(finished),
            account: Some(Uuid::now_v7()),
            endpoint: None,
            steps: readings(&[(10, 4.0)]),
        });
        let need = rates(
            &usage,
            account,
            &HashSet::from([run_session]),
            &[(finished, 0.5)],
        )
        .unwrap()
        .need
        .unwrap();
        assert!((need - 0.0042).abs() < 1e-6, "{need}");
    }

    #[test]
    fn without_a_fit_the_rates_are_each_windows_rise_over_the_slot_hours() {
        // Two slots for two hours, then one for four: 8 hours. The five-hour window rose 0.6 and 0.4 across a reset,
        // the week 0.1. A run went a day before, read once with two slots: 2 more hours, held for a step, and not over
        // the day with no run, which the gauge has no readings for: 10. Finished sessions held a slot for an hour and for half of one on average; one with no slot
        // time counted isn't averaged.
        let usage = Usage {
            step: 3600.0,
            five_hour: readings(&[(0, 0.2), (120, 0.8), (130, 0.0), (360, 0.4)]),
            seven_day: readings(&[(0, 0.5), (360, 0.6)]),
            slots_taken: readings(&[
                (-1500, 2.0),
                (0, 2.0),
                (60, 2.0),
                (120, 1.0),
                (180, 1.0),
                (240, 1.0),
                (300, 1.0),
                (360, 1.0),
            ]),
            spent: vec![],
        };
        let finished = [
            (Uuid::now_v7(), 1.0),
            (Uuid::now_v7(), 0.5),
            (Uuid::now_v7(), 0.0),
        ];
        let rates = rates(&usage, Uuid::now_v7(), &HashSet::new(), &finished).unwrap();
        assert!((rates.five_hour.per_slot - 0.1).abs() < 1e-9, "{rates:?}");
        assert!((rates.seven_day.per_slot - 0.01).abs() < 1e-9, "{rates:?}");
        assert_eq!((rates.five_hour.others, rates.seven_day.others), (0.0, 0.0));
        assert!(
            (rates.need.unwrap() - 0.01 * 0.75).abs() < 1e-9,
            "{rates:?}"
        );
    }

    #[test]
    fn there_are_no_rates_without_enough_to_go_by() {
        let window = readings(&[(0, 0.2), (60, 0.4)]);
        let one = readings(&[(0, 1.0), (60, 1.0)]);
        let usage = |five_hour: &[Reading], seven_day: &[Reading], slots_taken: &[Reading]| Usage {
            step: 3600.0,
            five_hour: five_hour.to_vec(),
            seven_day: seven_day.to_vec(),
            slots_taken: slots_taken.to_vec(),
            spent: vec![],
        };
        let rates = |usage: Usage| rates(&usage, Uuid::now_v7(), &HashSet::new(), &[]);
        // A window with no readings, or one: not taken for spending nothing.
        assert_eq!(rates(usage(&window, &[], &one)), None);
        assert_eq!(rates(usage(&window, &readings(&[(0, 0.3)]), &one)), None);
        // No slots held, or no rise.
        assert_eq!(
            rates(usage(&window, &window, &readings(&[(0, 0.0), (60, 0.0)]))),
            None
        );
        let flat = readings(&[(0, 0.2), (60, 0.2)]);
        assert_eq!(rates(usage(&flat, &window, &one)), None);
    }
}
